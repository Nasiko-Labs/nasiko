/**
 * "Needs you": what on the router page is waiting for the viewer, each with the one action that settles it. All of
 * it is read from data the page already holds (providers, configs, agents' routing, the catalog); nothing is asked
 * of the server.
 */
import { configPin, type RowRead } from './routing'
import type { CustomProvider, LlmConfig, ProviderCatalog } from './types'

export type Need =
  /** A provider the viewer added that none of their configs uses: it does nothing yet. */
  | { kind: 'unused-provider'; id: string; provider: CustomProvider }
  /** An agent whose one model can't call tools. */
  | { kind: 'no-tools'; id: string; agentId: string; agent: string; model: string }
  /** A provider whose last price update failed. */
  | { kind: 'stale-prices'; id: string; provider: CustomProvider }

const TIERS = ['tier1_model', 'tier2_model', 'tier3_model'] as const

/** The model every call of this routing uses, or null when it varies by request (tiers) or there is no config. */
function oneModel(read: RowRead): { provider: string; model: string } | null {
  if (read.state !== 'ok') return null
  const config = read.routing.llm_config
  if (!config) return null
  const model =
    read.routing.pinned_model ??
    configPin(config) ??
    (TIERS.some((t) => config[t]) ? null : config.model)
  return model ? { provider: config.provider, model } : null
}

export function needsYou({
  custom,
  configs,
  rows,
  catalog,
  viewer,
  dismissed,
}: {
  custom: readonly CustomProvider[] | undefined
  /** Undefined while loading: an unread list must not make every provider look unused. */
  configs: readonly LlmConfig[] | undefined
  rows: readonly {
    agent: { id: string; name: string; display_name?: string | null }
    read: RowRead
  }[]
  catalog: readonly ProviderCatalog[] | undefined
  viewer: string | undefined
  /** Provider ids whose "not used yet" note the viewer dismissed. */
  dismissed: ReadonlySet<string>
}): Need[] {
  const out: Need[] = []
  const used = new Set((configs ?? []).map((c) => c.provider))
  for (const p of custom ?? []) {
    if (configs && viewer && p.created_by === viewer && !used.has(p.label) && !dismissed.has(p.id))
      out.push({ kind: 'unused-provider', id: `unused:${p.id}`, provider: p })
  }
  const noTools = new Set(
    (catalog ?? []).flatMap((g) =>
      g.models.filter((m) => m.supports_tools === false).map((m) => `${g.provider}/${m.model}`),
    ),
  )
  for (const r of rows) {
    const m = oneModel(r.read)
    if (m && noTools.has(`${m.provider}/${m.model}`))
      out.push({
        kind: 'no-tools',
        id: `no-tools:${r.agent.id}`,
        agentId: r.agent.id,
        agent: r.agent.display_name || r.agent.name,
        model: m.model,
      })
  }
  for (const p of custom ?? []) {
    if (p.last_pricing_sync_status === 'failed')
      out.push({ kind: 'stale-prices', id: `prices:${p.id}`, provider: p })
  }
  return out
}
