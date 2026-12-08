/**
 * Agents shared with the viewer, on the LLM router page: rows of the agents table, after the viewer's own, marked
 * "Shared with you" in the Owner column and on a filter tab of their own. A row reads like an owned one (config,
 * model, key, spend, Change); Change is a menu of the viewer's configs. Picking one PUTs it, Follow my default
 * DELETEs; the row shows the server's choice, and a failed write leaves it as it was.
 */
import { act, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { delay, http, HttpResponse } from 'msw'
import { afterEach, describe, expect, it } from 'vitest'
import { apiFetch } from '@nasiko/data-access/client'
import { directoryQuery } from '@nasiko/features/agents/api'
import type { Agent } from '@nasiko/features/agents/types'
import { configureMocks, routerMockState } from '@nasiko/mocks/handlers'
import { configId } from '@nasiko/mocks/router'
import { ADMIN_ID } from '@nasiko/mocks/seed-harness'
import { fmtInt } from '@nasiko/ui/lib/format'
import { now, seed, setupPinnedSeed } from '@nasiko/testing/pinnedSeed'
import { renderApp } from '@nasiko/testing/renderApp'
import { recordRequestBodies, recordRequests, server } from '@nasiko/testing/setup'
import { copy } from './copy'
import { AGENTS_PAGE } from './tuning'

setupPinnedSeed()
afterEach(() => configureMocks({ seed, now, loggedIn: true, superuser: null, routerVariants: [] }))

const BADGE = 'Shared with you'
/** The menu's item for no choice, and what a row then says beside the viewer's default config. */
const FOLLOW = 'Follow my default'
const DEFAULT = copy.source.default
const RESEARCH_TIERS = configId(2)
const mineUrl = (id: string) => `/api/agents/${id}/my-llm-config`
const isMine = (u: URL) => u.pathname.endsWith('/my-llm-config')
const firstPage = () => apiFetch<Agent[]>('/api/agents?limit=100')
/** The directory answers two of the viewer's own agents and `n` of others', so the rows' ids are known up front. */
async function shareWith(n: number) {
  const page = await firstPage()
  const own = page.filter((a) => a.owner_id === ADMIN_ID).slice(0, 2)
  const shared = page.filter((a) => a.owner_id !== ADMIN_ID).slice(0, n)
  expect([own.length, shared.length]).toEqual([2, n])
  server.use(
    http.get('/api/agents', ({ request }) =>
      new URL(request.url).searchParams.has('owner')
        ? undefined
        : HttpResponse.json([...own, ...shared]),
    ),
  )
  return shared
}
/** The agents table: shared agents are rows of it. */
const sharedList = () => screen.findByRole('table', { name: copy.agentsTitle })
/** The table once every shared row has read its choice. */
const ready = async () => {
  const list = await sharedList()
  await waitFor(() => expect(list.querySelector('[data-shared]')).not.toBeNull())
  await waitFor(() => expect(within(list).queryAllByText(copy.readingRouting)).toHaveLength(0))
  return list
}
const rowIds = (list: HTMLElement) =>
  [...list.querySelectorAll('[data-shared]')].map((tr) => tr.getAttribute('data-agent'))
const rowOf = (list: HTMLElement, id: string) =>
  list.querySelector<HTMLElement>(`[data-shared][data-agent="${id}"]`)!
const changeOf = (row: HTMLElement) =>
  within(row).getByRole('button', { name: new RegExp(`^${copy.changeRouting}`) })
const choose = async (row: HTMLElement, option: string) => {
  await userEvent.click(changeOf(row))
  await userEvent.click(await screen.findByRole('menuitemradio', { name: option }))
}

describe('which agents', () => {
  it('lists the agents the viewer does not own after their own, marked as shared, and reads only those shown', async () => {
    const shared = await shareWith(3)
    const calls = recordRequests()
    const { router } = renderApp('/router')
    const list = await sharedList()
    // The viewer's 19 fill the first page and most of the second: the shared ones follow them.
    expect(list.querySelector('[data-shared]')).toBeNull()
    await userEvent.click(screen.getByRole('link', { name: 'Go to next page' }))
    await ready()
    // Same table, another value in the Owner column, and it can be ticked like any row.
    const rows = [...list.querySelectorAll('tr[data-agent]')]
    const firstShared = rows.findIndex((r) => r.hasAttribute('data-shared'))
    expect(firstShared).toBeGreaterThan(0)
    expect(rows.slice(firstShared).every((r) => r.hasAttribute('data-shared'))).toBe(true)
    for (const r of rows.slice(firstShared)) {
      expect(r).toHaveTextContent(BADGE)
      expect(within(r as HTMLElement).getByRole('checkbox')).toBeEnabled()
    }
    expect(within(rows[0] as HTMLElement).queryByText(BADGE)).toBeNull()
    // Their tab lists all of them, from its first page, and nothing of the viewer's own.
    await userEvent.click(screen.getByRole('tab', { name: copy.summaryShared('3') }))
    await waitFor(() => expect(router.state.location.search).toEqual({ source: 'shared' }))
    await waitFor(() => expect(rowIds(list).sort()).toEqual(shared.map((a) => a.id).sort()))
    expect(list.querySelectorAll('tr[data-agent]:not([data-shared])')).toHaveLength(0)
    await waitFor(() => expect(within(list).queryAllByText(copy.readingRouting)).toHaveLength(0))
    expect([...new Set(calls.urls.filter(isMine).map((u) => u.pathname))].sort()).toEqual(
      shared.map((a) => mineUrl(a.id)).sort(),
    )
    calls.stop()
  })

  it('reads a page of shared agents at a time, so the page reads a bounded number', async () => {
    let inFlight = 0
    let peak = 0
    // Count, then fall through to the mock (a resolver that returns nothing passes the request on).
    server.use(
      http.get('/api/agents/:id/my-llm-config', async () => {
        peak = Math.max(peak, ++inFlight)
        await delay(20)
        inFlight--
      }),
    )
    const calls = recordRequests()
    const { queryClient } = renderApp('/router?source=shared')
    const list = await ready()
    const others = queryClient
      .getQueryData<Agent[]>(directoryQuery.queryKey)!
      .filter((a) => a.owner_id !== ADMIN_ID)
    expect(others.length).toBeGreaterThan(AGENTS_PAGE)
    expect(rowIds(list)).toHaveLength(AGENTS_PAGE)
    expect(calls.urls.filter(isMine)).toHaveLength(AGENTS_PAGE)
    expect(
      screen.getByRole('tab', { name: copy.summaryShared(String(others.length)) }),
    ).toBeVisible()
    // Through the router's limiter, as the routing reads are: at most 4 at a time.
    expect(peak).toBeGreaterThan(1)
    expect(peak).toBeLessThanOrEqual(4)
    expect(
      screen.getByText(copy.pageRange('1', String(AGENTS_PAGE), fmtInt(others.length))),
    ).toBeInTheDocument()
    await userEvent.click(screen.getByRole('link', { name: 'Go to next page' }))
    const second = Math.min(others.length - AGENTS_PAGE, AGENTS_PAGE)
    await waitFor(() => expect(rowIds(list)).toHaveLength(second))
    await waitFor(() => expect(within(list).queryAllByText(copy.readingRouting)).toHaveLength(0))
    expect(calls.urls.filter(isMine)).toHaveLength(AGENTS_PAGE + second)
    calls.stop()
  })

  it('has no shared rows when the viewer owns everything they can see', async () => {
    const owned = (await firstPage()).filter((a) => a.owner_id === ADMIN_ID)
    server.use(http.get('/api/agents', () => HttpResponse.json(owned)))
    const { queryClient } = renderApp('/router')
    await screen.findByRole('table', { name: copy.agentsTitle })
    await waitFor(() =>
      expect(queryClient.getQueryState(directoryQuery.queryKey)?.status).toBe('success'),
    )
    expect(document.querySelector('[data-shared]')).toBeNull()
    // The tab stays, at zero, like Not set up.
    expect(screen.getByRole('tab', { name: copy.summaryShared('0') })).toBeInTheDocument()
  })

  it('says so, with Retry, when the agent list cannot be read', async () => {
    let fail = true
    server.use(
      http.get('/api/agents', ({ request }) =>
        fail && !new URL(request.url).searchParams.has('owner')
          ? new HttpResponse('internal error', { status: 500 })
          : undefined,
      ),
    )
    renderApp('/router?source=shared')
    const failed = await screen.findByText('Couldn’t list the agents shared with you')
    fail = false
    await userEvent.click(within(failed.parentElement!).getByRole('button', { name: copy.retry }))
    await ready()
  })
})

describe('the choice', () => {
  it('shows the server’s current choice, and the viewer’s default for an agent with none', async () => {
    const [first, second] = await shareWith(2)
    routerMockState().mine.set(first!.id, RESEARCH_TIERS)
    renderApp('/router?source=shared')
    const list = await ready()
    expect(rowOf(list, first!.id)).toHaveTextContent('research-tiers')
    expect(rowOf(list, first!.id)).not.toHaveTextContent(DEFAULT)
    // No choice: the viewer's default config, said to be that, with its model and key like any row.
    const fallback = routerMockState().configs.find((c) => c.is_default && !c.deleted)!
    expect(rowOf(list, second!.id)).toHaveTextContent(fallback.name)
    expect(rowOf(list, second!.id)).toHaveTextContent(DEFAULT)
  })

  it('shows the default for a config the viewer no longer has, not its id', async () => {
    const [target] = await shareWith(1)
    server.use(
      http.get(mineUrl(target!.id), () =>
        HttpResponse.json({
          data: { agent_id: target!.id, llm_config_id: configId(99), llm_config: null },
          status_code: 200,
          message: 'ok',
        }),
      ),
    )
    renderApp('/router?source=shared')
    const list = await ready()
    expect(rowOf(list, target!.id)).toHaveTextContent(DEFAULT)
    expect(rowOf(list, target!.id)).not.toHaveTextContent(configId(99))
  })

  it('picking a config sends a PUT with its id, and only that row is read again', async () => {
    const [target] = await shareWith(2)
    // The re-read after the write is held, to see what the row shows while it is outstanding.
    let gets = 0
    let release = () => {}
    const held = new Promise<void>((r) => (release = r))
    server.use(
      http.get(mineUrl(target!.id), async () => {
        if (++gets === 2) await held
      }),
    )
    const rec = recordRequestBodies()
    renderApp('/router?source=shared')
    const list = await ready()
    const row = rowOf(list, target!.id)
    await choose(row, 'research-tiers')
    await waitFor(() => expect(gets).toBe(2))
    await act(async () => {})
    expect(row).toHaveTextContent('research-tiers')
    expect(changeOf(row)).toBeDisabled()
    release()
    await waitFor(() => expect(changeOf(row)).toBeEnabled())
    expect(row).toHaveTextContent('research-tiers')
    await rec.flush()
    const puts = rec.requests.filter((r) => r.method === 'PUT')
    expect(puts.map((r) => [r.url.pathname, r.body])).toEqual([
      [mineUrl(target!.id), { llm_config_id: RESEARCH_TIERS }],
    ])
    expect(routerMockState().mine.get(target!.id)).toBe(RESEARCH_TIERS)
    const reads = rec.requests.filter((r) => r.method === 'GET' && isMine(r.url))
    expect(reads.filter((r) => r.url.pathname === mineUrl(target!.id))).toHaveLength(2)
    expect(reads).toHaveLength(2 + 1)
    rec.stop()
  })

  it('Follow my default sends a DELETE and the row shows the default', async () => {
    const [target] = await shareWith(1)
    routerMockState().mine.set(target!.id, RESEARCH_TIERS)
    const rec = recordRequestBodies()
    renderApp('/router?source=shared')
    const list = await ready()
    await choose(rowOf(list, target!.id), FOLLOW)
    await waitFor(() => expect(rowOf(list, target!.id)).toHaveTextContent(DEFAULT))
    await rec.flush()
    expect(rec.requests.filter((r) => r.method === 'DELETE').map((r) => r.url.pathname)).toEqual([
      mineUrl(target!.id),
    ])
    expect(routerMockState().mine.has(target!.id)).toBe(false)
    rec.stop()
  })

  it.each([
    { method: 'PUT', stored: undefined, pick: 'research-tiers', shown: DEFAULT },
    { method: 'DELETE', stored: RESEARCH_TIERS, pick: FOLLOW, shown: 'research-tiers' },
  ])('a failed $method shows the error and keeps the previous value', async (c) => {
    const [target] = await shareWith(1)
    if (c.stored) routerMockState().mine.set(target!.id, c.stored)
    server.use(
      http.all(mineUrl(target!.id), ({ request }) =>
        request.method === c.method
          ? new HttpResponse('internal error', { status: 500 })
          : undefined,
      ),
    )
    renderApp('/router?source=shared')
    const row = rowOf(await ready(), target!.id)
    await choose(row, c.pick)
    expect(await within(row).findByRole('alert')).toHaveTextContent(
      copy.errUnmapped('internal error', 500),
    )
    await waitFor(() => expect(changeOf(row)).toBeEnabled())
    expect(row).toHaveTextContent(c.shown)
    expect(routerMockState().mine.get(target!.id)).toBe(c.stored)
  })

  it('a click on a shared row opens its menu of configs', async () => {
    const [target] = await shareWith(1)
    renderApp('/router?source=shared')
    const row = rowOf(await ready(), target!.id)
    await userEvent.click(within(row).getAllByRole('cell')[4]!)
    expect(await screen.findByRole('menuitemradio', { name: FOLLOW })).toBeChecked()
    expect(screen.queryByRole('dialog')).toBeNull()
  })

  it('a row that cannot be read says so and reads again on Retry', async () => {
    const [target] = await shareWith(1)
    let fail = true
    server.use(
      http.get(mineUrl(target!.id), () =>
        fail ? new HttpResponse('internal error', { status: 500 }) : undefined,
      ),
    )
    renderApp('/router?source=shared')
    const row = rowOf(await sharedList(), target!.id)
    expect(await within(row).findByText(copy.couldntRead)).toBeInTheDocument()
    expect(changeOf(row)).toBeDisabled()
    fail = false
    await userEvent.click(within(row).getByRole('button', { name: copy.retry }))
    await waitFor(() => expect(row).toHaveTextContent(DEFAULT))
    expect(changeOf(row)).toBeEnabled()
  })
})
