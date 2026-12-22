/** `llm_key_saved` counts every place a key is stored: a config and a custom provider (Model providers page). */
import { QueryClientProvider } from '@tanstack/react-query'
import type { AnyRouter } from '@tanstack/react-router'
import { act, renderHook, waitFor } from '@testing-library/react'
import type { ReactNode } from 'react'
import { afterEach, describe, expect, it } from 'vitest'
import { setProductSink, type ProductProps } from '@nasiko/app-core/analytics'
import { createQueryClient } from '@nasiko/app-core/queryClient'
import { setupPinnedSeed } from '@nasiko/testing/pinnedSeed'
import { useSaveCustomProvider } from './api'

setupPinnedSeed()

const router = {
  state: { location: { pathname: '/providers', href: '/providers' } },
  navigate: async () => {},
} as unknown as AnyRouter

const events: [string, ProductProps][] = []
let stop: () => void = () => {}
afterEach(() => {
  stop()
  events.length = 0
})

function setup() {
  stop = setProductSink((event, props) => events.push([event, props]))
  const qc = createQueryClient(() => router, { retry: false })
  const wrapper = ({ children }: { children: ReactNode }) => (
    <QueryClientProvider client={qc}>{children}</QueryClientProvider>
  )
  return renderHook(() => useSaveCustomProvider(), { wrapper })
}

describe('llm_key_saved from a custom provider', () => {
  it('is sent when a new provider is saved with its key', async () => {
    const hook = setup()
    act(() =>
      hook.result.current.mutate({
        mode: 'create',
        body: {
          display_name: 'Lab vLLM',
          base_url: 'https://llm.example.com/v1',
          kind: 'openai',
          api_key: 'sk-test',
          catalog_sync_enabled: false,
        },
      }),
    )
    await waitFor(() => expect(hook.result.current.isSuccess).toBe(true))
    expect(events).toContainEqual(['llm_key_saved', { mode: 'create', kind: 'custom_provider' }])
  })

  it('is not sent for an edit that leaves the key alone', async () => {
    const hook = setup()
    act(() =>
      hook.result.current.mutate({ mode: 'update', id: 'cp-1', body: { display_name: 'Renamed' } }),
    )
    await waitFor(() =>
      expect(hook.result.current.isSuccess || hook.result.current.isError).toBe(true),
    )
    expect(events.filter(([e]) => e === 'llm_key_saved')).toEqual([])
  })
})
