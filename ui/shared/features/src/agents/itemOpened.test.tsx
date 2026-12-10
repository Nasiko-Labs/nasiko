/** `item_opened` (NAS-1875): what was opened, never which one. */
import { waitFor } from '@testing-library/react'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { setProductSink, type ProductEvent, type ProductProps } from '@nasiko/app-core/analytics'
import { seed, setupPinnedSeed } from '@nasiko/testing/pinnedSeed'
import { renderApp } from '@nasiko/testing/renderApp'

setupPinnedSeed()

let unregister = () => {}
afterEach(() => unregister())

describe('opening an agent', () => {
  it('says what kind it is, whose it is and its state, once, without its id or name', async () => {
    const sink = vi.fn<(event: ProductEvent, props: ProductProps) => void>()
    unregister = setProductSink(sink)
    const agent = seed.agents[0]!
    renderApp(`/agents/${agent.id}`)
    const opened = () => sink.mock.calls.filter(([e]) => e === 'item_opened').map(([, p]) => p)
    await waitFor(() => expect(opened()).toHaveLength(1), { timeout: 60_000 })
    const props = opened()[0]!
    expect(props.kind).toBe('agent')
    expect(['own', 'others']).toContain(props.origin)
    expect(typeof props.status).toBe('string')
    const text = JSON.stringify(props)
    expect(text).not.toContain(agent.id)
    expect(text).not.toContain(agent.name)
  }, 90_000)
})
