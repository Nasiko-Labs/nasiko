/**
 * `app_page_view` (`_app.tsx` `usePageViews`): one per URL the router settles on, naming the route and the route the
 * person came from; a link merely hovered (preloaded) or a layout mounted again is not a view.
 */
import { screen, waitFor } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { setProductSink, type ProductEvent, type ProductProps } from '@nasiko/app-core/analytics'
import { setupPinnedSeed } from '@nasiko/testing/pinnedSeed'
import { renderApp } from '@nasiko/testing/renderApp'

setupPinnedSeed()

let unregister = () => {}
afterEach(() => unregister())

function recordViews() {
  const sink = vi.fn<(event: ProductEvent, props: ProductProps) => void>()
  unregister = setProductSink(sink)
  return () => sink.mock.calls.filter(([e]) => e === 'app_page_view').map(([, p]) => p)
}

describe('page views', () => {
  it('counts each page once, with where the person came from, and not a hovered link', async () => {
    const views = recordViews()
    const { router } = renderApp('/status')
    await waitFor(() => expect(views()).toEqual([{ route: '/_app/status' }]))

    // Hovering a nav link preloads its route: not a view.
    await userEvent.hover(await screen.findByRole('link', { name: 'Monitor' }))
    await new Promise((r) => setTimeout(r, 300))
    expect(views()).toHaveLength(1)

    await router.navigate({ to: '/agents' })
    await waitFor(() => expect(views()).toHaveLength(2))
    expect(views()[1]).toEqual({ route: '/_app/agents/', from_route: '/_app/status' })

    // A search change on the same page is not another view.
    await router.navigate({ to: '/agents', search: { q: 'pr' } as never })
    await new Promise((r) => setTimeout(r, 300))
    expect(views()).toHaveLength(2)
  })

  it('does not count the same page again when the layout mounts again', async () => {
    const views = recordViews()
    renderApp('/agents')
    await new Promise((r) => setTimeout(r, 500))
    expect(views()).toEqual([])
  })
})
