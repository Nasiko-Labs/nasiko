/**
 * Small shared pieces of the router page: the KeySource chip, source badges, the routing sentence and the
 * page's polite announcer (plan §4.7). Labels are never colour-only.
 */
import { AlertTriangle, Building2, KeyRound, Plug } from 'lucide-react'
import type { ComponentProps, ReactNode } from 'react'
import { Badge } from '@nasiko/ui/primitives/badge'
import { Button } from '@nasiko/ui/primitives/button'
import { Tooltip, TooltipContent, TooltipTrigger } from '@nasiko/ui/primitives/tooltip'
import { cn } from '@nasiko/ui/lib/utils'
import { Announcer as SharedAnnouncer } from '@nasiko/ui/composites/announcer'
import { ProviderIcon } from '@nasiko/ui/composites/provider-icon'
import { AgentMark } from '@nasiko/features/agents/components/bits'
import { harnessIntegration } from '@nasiko/features/agents/status'
import type { Agent } from '@nasiko/features/agents/types'
import { copy } from '../copy'
import { sourceLabel } from '../format'
import type { KeySource, Sentence } from '../routing'
import type { RoutingSource } from '../types'

export function KeySourceChip({ source, className }: { source: KeySource; className?: string }) {
  const user = source.kind === 'user'
  const Icon = user ? KeyRound : Building2
  const label = user
    ? copy.yourKey(source.secret)
    : source.kind === 'granted'
      ? copy.providedKey
      : copy.platformKey
  return (
    <span
      title={label}
      className={cn(
        'inline-flex max-w-full items-center gap-1 rounded-md border border-border bg-muted px-1.5 py-0.5 text-xs text-muted-foreground',
        className,
      )}
    >
      <Icon className="size-3 shrink-0" aria-hidden />
      <span className="truncate">{label}</span>
    </span>
  )
}

/** A router warning (DESIGN.md "Router surfaces"): a 14 px triangle in --warning beside the text, never colour alone. */
export function Warn({
  children,
  className,
  id,
  testId,
}: {
  children: ReactNode
  className?: string
  id?: string
  testId?: string
}) {
  return (
    <p
      id={id}
      data-testid={testId}
      className={cn('flex items-start gap-1 text-xs text-warning', className)}
    >
      <AlertTriangle className="mt-px size-3.5 shrink-0" aria-hidden />
      <span>{children}</span>
    </p>
  )
}

export function SourceBadge({
  source,
  viewerIsOwner = true,
  granted = false,
}: {
  source: RoutingSource
  viewerIsOwner?: boolean
  granted?: boolean
}) {
  return (
    <Badge variant="outline" data-source={source}>
      {sourceLabel(source, viewerIsOwner, granted)}
    </Badge>
  )
}

/** The row form of a routing sentence; a tiered row lists its models in a tooltip. */
export function SentenceText({
  sentence,
  full = false,
  className,
}: {
  sentence: Sentence
  full?: boolean
  className?: string
}) {
  if (full || sentence.kind !== 'tiered')
    return <span className={className}>{full ? sentence.full : sentence.short}</span>
  return (
    <Tooltip>
      <TooltipTrigger
        render={
          <LinkButton
            className={cn('font-normal text-inherit underline decoration-dotted', className)}
          />
        }
      >
        {sentence.short}
      </TooltipTrigger>
      <TooltipContent>{sentence.full}</TooltipContent>
    </Tooltip>
  )
}

/** An inline text action: shadcn `Button` as a link, sized to its text (44 px tall on touch). */
export function LinkButton({ className, ...props }: ComponentProps<typeof Button>) {
  return (
    <Button
      type="button"
      variant="link"
      className={cn(
        'h-auto p-0 text-left whitespace-normal has-[>svg]:px-0 pointer-coarse:min-h-11',
        className,
      )}
      {...props}
    />
  )
}

// ─── the page's one polite live region ──────────────────────────────────────

/** Wraps the page: the shared one polite live region, with the id the router's tests read. */
export function Announcer({ children }: { children: ReactNode }) {
  return <SharedAnnouncer testId="router-announcer">{children}</SharedAnnouncer>
}

/**
 * A provider's mark in a 24 px tile, for a list of providers: its brand mark where there is one, else its monogram,
 * so a provider someone added lines up with the built-in ones.
 */
export function ProviderMark({ provider, name }: { provider: string; name: string }) {
  return (
    <ProviderIcon
      provider={provider}
      className="size-6 shrink-0 rounded-md bg-muted p-1.5 text-foreground"
      fallback={<AgentMark name={name} size={24} />}
    />
  )
}

/** A provider's mark beside a model or a sentence: small, in the text's muted ink; a plug for one with no mark. */
export function ProviderGlyph({ provider }: { provider: string }) {
  return (
    <ProviderIcon
      provider={provider}
      className="size-3.5 shrink-0 text-muted-foreground"
      fallback={<Plug className="size-3.5 shrink-0 text-muted-foreground" aria-hidden />}
    />
  )
}

/**
 * The monogram's tints, as the Marketplace's tiles: a chart series' fill. The letter is in the text's ink, not the
 * series' edge shade as the Marketplace's icons are: an edge shade on its own tint is 3.1-3.6:1, under the 4.5:1 text
 * needs (axe, `e2e/demo.spec.ts`).
 */
const TINTS = [
  'bg-chart-1/15 text-foreground',
  'bg-chart-2/25 text-foreground',
  'bg-chart-3/15 text-foreground',
  'bg-chart-4/25 text-foreground',
  'bg-chart-5/20 text-foreground',
] as const

/**
 * An agent's tile in the agents table. A coding harness wears its maker's mark (Claude Code, Codex, Cursor); any
 * other agent its monogram on one of five tints, picked from its id so it is the same on every visit.
 */
export function AgentTile({ agent }: { agent: Agent }) {
  const name = agent.display_name || agent.name
  const tint = TINTS[[...agent.id].reduce((sum, ch) => sum + ch.charCodeAt(0), 0) % TINTS.length]
  const monogram = <AgentMark name={name} size={28} className={tint} />
  const harness = harnessIntegration(agent)
  return harness ? (
    <ProviderIcon
      provider={harness}
      className="size-7 shrink-0 rounded-md bg-muted p-1.5 text-foreground"
      fallback={monogram}
    />
  ) : (
    monogram
  )
}
