/** needs.ts: what "Needs you" lists, and what it must leave out. */
import { describe, expect, it } from 'vitest'
import { needsYou } from './needs'
import type { RowRead } from './routing'
import type { CustomProvider, LlmConfig, ProviderCatalog, RoutingConfig } from './types'

const ME = 'me'
const provider = (over: Partial<CustomProvider>): CustomProvider => ({
  id: 'p1',
  label: 'together',
  display_name: 'Together AI',
  base_url: 'https://api.together.xyz/v1',
  default_model: null,
  catalog_sync_enabled: true,
  api_key_set: true,
  last_sync_at: null,
  last_sync_status: null,
  last_sync_error: null,
  created_at: '2026-01-01T00:00:00Z',
  created_by: ME,
  ...over,
})
const config = (over: Partial<RoutingConfig>) =>
  ({
    id: 'c1',
    provider: 'together',
    model: 'guard',
    fallback_models: [],
    ...over,
  }) as RoutingConfig
const row = (id: string, llm_config: RoutingConfig | null, pinned_model: string | null = null) => ({
  agent: { id, name: id },
  read: {
    state: 'ok',
    routing: {
      agent_id: id,
      llm_config_id: null,
      llm_config,
      source: 'attached',
      inbound_format: 'openai',
      pinned_model,
    },
  } as RowRead,
})
const catalog = [
  {
    provider: 'together',
    price_gated: true,
    hidden_models: 0,
    models: [
      { model: 'guard', pricing_available: true, supports_tools: false },
      { model: 'llama', pricing_available: true, supports_tools: true },
    ],
  },
] as ProviderCatalog[]
const base = { rows: [], catalog, viewer: ME, dismissed: new Set<string>() }
const kinds = (args: Parameters<typeof needsYou>[0]) => needsYou(args).map((n) => n.kind)

describe('needsYou', () => {
  it('lists a provider the viewer added that no config uses, until one does or it is dismissed', () => {
    const custom = [provider({})]
    expect(kinds({ ...base, custom, configs: [] })).toEqual(['unused-provider'])
    expect(kinds({ ...base, custom, configs: [config({}) as LlmConfig] })).toEqual([])
    expect(kinds({ ...base, custom, configs: [], dismissed: new Set(['p1']) })).toEqual([])
    // Someone else's provider, or configs still loading, is never "unused".
    expect(kinds({ ...base, custom: [provider({ created_by: 'other' })], configs: [] })).toEqual([])
    expect(kinds({ ...base, custom, configs: undefined })).toEqual([])
  })

  it('lists an agent whose one model can’t call tools, not one whose model varies or can', () => {
    const args = { ...base, custom: [], configs: [] }
    expect(kinds({ ...args, rows: [row('a', config({}))] })).toEqual(['no-tools'])
    expect(kinds({ ...args, rows: [row('a', config({ model: 'llama' }))] })).toEqual([])
    // An override decides the model; tier models make it vary by request.
    expect(kinds({ ...args, rows: [row('a', config({ model: 'llama' }), 'guard')] })).toEqual([
      'no-tools',
    ])
    expect(kinds({ ...args, rows: [row('a', config({ tier1_model: 'llama' }))] })).toEqual([])
  })

  it('lists a provider whose last price update failed', () => {
    const custom = [provider({ last_pricing_sync_status: 'failed' })]
    expect(kinds({ ...base, custom, configs: [config({}) as LlmConfig] })).toEqual(['stale-prices'])
  })
})
