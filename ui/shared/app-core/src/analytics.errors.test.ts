import { afterEach, describe, expect, it, vi } from 'vitest'
import { errorShown } from '@nasiko/ui/lib/errorShown'
import { productEvent, setProductSink, type ProductEvent, type ProductProps } from './analytics'

let unregister = () => {}
afterEach(() => unregister())

function record() {
  const sink = vi.fn<(event: ProductEvent, props: ProductProps) => void>()
  unregister = setProductSink(sink)
  return () => sink.mock.calls.filter(([e]) => e === 'error_shown').map(([, p]) => p)
}

describe('errors shown inside a page (NAS-1874)', () => {
  it('reports a card once per page view, with the page it was on and no message', () => {
    const errors = record()
    productEvent('app_page_view', { route: '/_app/agents/' })
    errorShown('panel', '500')
    errorShown('panel', '500')
    errorShown('panel', '403')
    errorShown('state', 'error')
    expect(errors()).toEqual([
      { area: '/_app/agents/', kind: 'panel', code: '500' },
      { area: '/_app/agents/', kind: 'panel', code: '403' },
      { area: '/_app/agents/', kind: 'state', code: 'error' },
    ])
    productEvent('app_page_view', { route: '/_app/workflows/', from_route: '/_app/agents/' })
    errorShown('panel', '500')
    expect(errors().at(-1)).toEqual({ area: '/_app/workflows/', kind: 'panel', code: '500' })
  })
})
