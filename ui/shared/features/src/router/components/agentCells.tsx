/**
 * The agents table's cells, shared by an owned agent's row and a shared agent's: the model its calls use, whose key
 * pays, and its 30-day spend.
 */
import { Building2, KeyRound, Plug, type LucideIcon } from 'lucide-react'
import { fmtInt, fmtMoney } from '@nasiko/ui/lib/format'
import { cn } from '@nasiko/ui/lib/utils'
import { copy } from '../copy'
import { configPin, isRoutable, keySource, routingSentence, type GrantedKey } from '../routing'
import type { AgentUsage, RoutingConfig } from '../types'
import { ProviderGlyph, SentenceText } from './bits'

export interface SpendState {
  byAgent: Map<string, AgentUsage>
  failed: boolean
  pending: boolean
  /** Calls from rows the page dropped (deleted agents, other owners). */
  dropped: number
  partial: boolean
  anyUnpriced: boolean
}

// A table from md (plan §4.2). Below 768 px each row stacks, and the header stays for screen readers only.
export const ROW = 'group/row text-sm max-md:grid max-md:gap-1.5 max-md:px-4 max-md:py-2.5'
/** A row whose Change can open: the whole row opens it. */
export const ROW_OPENS = 'cursor-pointer hover:bg-muted/40'
export const ROW_STILL = 'hover:bg-transparent'
/** The row's Change button: there for the keyboard and touch always, for a mouse once the row is pointed at. */
export const CHANGE_BUTTON =
  'h-8 px-2 text-primary-text transition-opacity pointer-coarse:min-h-11 md:pointer-fine:opacity-0 md:pointer-fine:group-hover/row:opacity-100 md:pointer-fine:focus-visible:opacity-100 md:pointer-fine:aria-expanded:opacity-100 md:pointer-fine:disabled:opacity-0 md:pointer-fine:group-hover/row:disabled:opacity-50'
export const CELL =
  'p-0 whitespace-normal max-md:block md:px-1.5 md:py-2.5 md:first:pl-4 md:last:pr-4'

export function SpendCell({ agentId, spend }: { agentId: string; spend: SpendState }) {
  if (spend.pending) return <span aria-busy="true">…</span>
  const none = (label: string) => (
    <span>
      <span aria-hidden>—</span>
      <span className="sr-only">{label}</span>
    </span>
  )
  // The reason is shown once, in the footer; each cell only marks the gap.
  if (spend.failed) return none(copy.spendFailed)
  const u = spend.byAgent.get(agentId)
  if (!u || u.traces === 0) return none(copy.spendNone)
  // COALESCE(SUM(cost_usd), 0): calls with no price add $0, so $0 with calls means unpriced.
  const unpriced = u.total_cost_usd === 0
  return (
    <span className="text-foreground tabular-nums" title={copy.spendCalls(fmtInt(u.traces))}>
      {fmtMoney(u.total_cost_usd)}
      {unpriced ? copy.unpricedMark : ''}
    </span>
  )
}

/** The model a row's calls use, on one line, tagged when an override or a pin fixes it; the tooltip has the rest. */
export function ModelCell({
  config,
  pinned,
  granted = null,
}: {
  config: RoutingConfig | null
  /** The agent's own override, which wins over the config. */
  pinned: string | null
  /** The key grant that covers the agent, which runs instead of both. */
  granted?: GrantedKey | null
}) {
  const sentence = routingSentence(config, pinned, granted)
  const provider = granted?.provider ?? config?.provider
  const glyph = provider ? <ProviderGlyph provider={provider} /> : null
  if (sentence.kind === 'tiered')
    return (
      <span className="flex min-w-0 items-center gap-2">
        {glyph}
        <SentenceText sentence={sentence} />
      </span>
    )
  const [model, tag] =
    sentence.kind === 'granted'
      ? [granted?.model ?? '-', null]
      : sentence.kind === 'override'
        ? [pinned, copy.rowOverride]
        : sentence.kind === 'pinned'
          ? [config ? configPin(config) : null, copy.rowPinned]
          : sentence.kind === 'single'
            ? [config?.model ?? '—', null]
            : [copy.rowAsks, null]
  return (
    <span className="flex min-w-0 items-center gap-2" title={sentence.full}>
      {glyph}
      <span className="flex min-w-0 items-baseline gap-2">
        <span className={cn('truncate', sentence.kind === 'none' && 'text-muted-foreground')}>
          {model}
        </span>
        {tag ? <span className="shrink-0 text-xs text-muted-foreground">{tag}</span> : null}
      </span>
    </span>
  )
}

/** Whose key pays, on one line: yours, the platform's, or the one saved with a provider someone added. */
export function PaidCell({
  config,
  granted = null,
}: {
  config: RoutingConfig | null
  granted?: GrantedKey | null
}) {
  const key = keySource(config, granted)
  const paid = (Icon: LucideIcon, text: string, title?: string) => (
    <span className="flex min-w-0 items-center gap-1.5" title={title}>
      <Icon className="size-3.5 shrink-0 text-muted-foreground" aria-hidden />
      <span className="truncate">{text}</span>
    </span>
  )
  if (key.kind === 'granted') return paid(Building2, copy.providedKey)
  if (key.kind === 'user') return paid(KeyRound, copy.paidYourKey, key.secret)
  // No built-in provider: the "platform" key is the one saved with the added provider.
  if (config && !isRoutable(config.provider, []))
    return paid(Plug, copy.providersKey, copy.savedWith(config.provider))
  return paid(Building2, copy.platformKey)
}
