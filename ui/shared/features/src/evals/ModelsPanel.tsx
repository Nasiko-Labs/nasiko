/**
 * The Models panel (PRD "Models panel"): the baseline is the original sessions (the sessions' own model is never
 * re-run), with what they cost for the ticked tasks; then models from the connected providers with their prices, the
 * inflated-score warning before the run, unpriced models shown but disabled, and Advanced.
 */
import { Link } from '@tanstack/react-router'
import { AlertTriangle, ChevronDown, Plus } from 'lucide-react'
import { useState } from 'react'
import { cn } from '@nasiko/ui/lib/utils'
import { Button } from '@nasiko/ui/primitives/button'
import { Checkbox } from '@nasiko/ui/primitives/checkbox'
import {
  Collapsible,
  CollapsibleContent,
  CollapsibleTrigger,
} from '@nasiko/ui/primitives/collapsible'
import { Label } from '@nasiko/ui/primitives/label'
import { Skeleton } from '@nasiko/ui/primitives/skeleton'
import { useModels } from './api'
import { copy } from './copy'
import { usd } from './logic'
import { Chip, Panel, SectionLabel } from './parts'
import type { ModelPicks } from './picks'

export function ModelsPanel({
  evalId,
  picks,
  setPicks,
  builders,
  original,
}: {
  evalId: string
  picks: ModelPicks
  setPicks: (p: ModelPicks) => void
  builders: readonly string[]
  /** What the original sessions cost for the ticked tasks (`tasks` null: the ones built so far). */
  original: { cost: number; tasks: number | null } | null
}) {
  const models = useModels(evalId)
  const [advanced, setAdvanced] = useState(false)
  if (!models.data)
    return (
      <Panel title={copy.models.title} hint={copy.models.intro}>
        <div className="flex flex-col gap-3 p-4">
          <Skeleton className="h-12" />
          <Skeleton className="h-12" />
          <Skeleton className="h-12" />
        </div>
      </Panel>
    )
  const { baseline } = models.data
  const toggle = (id: string, on: boolean) => {
    const next = new Set(picks.models)
    if (on) next.add(id)
    else next.delete(id)
    setPicks({ ...picks, models: next })
  }
  return (
    <Panel title={copy.models.title} hint={copy.models.intro}>
      <SectionLabel>{copy.models.baseline}</SectionLabel>
      <div className="px-4 pt-2 pb-3">
        <div className="flex items-center gap-2">
          <span className="text-sm font-medium">{copy.models.originalSessions}</span>
          <Chip tone="line">{copy.models.baseline}</Chip>
        </div>
        <div className="text-xs text-muted-foreground">
          {[baseline.name, baseline.provider].filter(Boolean).join(' · ')}
        </div>
        {original ? (
          <div className="mt-1.5 flex items-baseline gap-1.5">
            <span className="text-lg font-semibold tabular-nums">{usd(original.cost)}</span>
            <span className="text-xs text-muted-foreground">
              {original.tasks === null
                ? copy.models.originalSoFar
                : copy.models.originalFor(original.tasks)}
            </span>
          </div>
        ) : null}
        <p className="mt-2 text-xs">{copy.models.originalWhy}</p>
      </div>
      <SectionLabel>{copy.models.compareAgainst}</SectionLabel>
      <div className="flex flex-col gap-3.5 px-4 pt-1 pb-3">
        {models.data.models.map((m) => {
          const priced = m.input !== null && m.output !== null
          const id = `model-${m.id}`
          return (
            <div key={m.id} className={cn('flex items-start gap-2.5', !priced && 'opacity-60')}>
              <Checkbox
                id={id}
                className="mt-0.5"
                checked={priced && picks.models.has(m.id)}
                disabled={!priced}
                onCheckedChange={(v) => toggle(m.id, !!v)}
                aria-label={m.name}
              />
              <div className="min-w-0">
                <Label htmlFor={id} className="text-sm font-medium">
                  {m.name}
                </Label>
                <div className="text-xs text-muted-foreground">
                  {m.provider} ·{' '}
                  {m.input !== null && m.output !== null
                    ? copy.models.price(m.input, m.output)
                    : copy.models.noPrice}
                  {m.setup ? ` · ${copy.models.setup(m.setup)}` : ''}
                </div>
                {builders.includes(m.name) ? (
                  <p className="mt-2 flex gap-1.5 text-xs text-warning">
                    <AlertTriangle aria-hidden className="mt-0.5 size-3.5 shrink-0" />
                    {copy.models.builder}
                  </p>
                ) : null}
                {!priced ? (
                  <p className="mt-2 flex flex-wrap items-center gap-1.5 text-xs">
                    {copy.models.noPriceWhy}
                    <Link to="/router" className="font-medium underline underline-offset-2">
                      {copy.models.addPrice}
                    </Link>
                  </p>
                ) : null}
              </div>
            </div>
          )
        })}
        <Link
          to="/router"
          className="flex w-fit items-center gap-1 text-xs font-medium underline underline-offset-2"
        >
          <Plus aria-hidden className="size-3.5" />
          {copy.models.connectAnother}
        </Link>
      </div>
      <Collapsible open={advanced} onOpenChange={setAdvanced} className="border-t border-border">
        <CollapsibleTrigger
          render={
            <Button variant="ghost" className="w-full justify-start rounded-none px-4 font-medium">
              <ChevronDown
                aria-hidden
                className={cn('transition-transform', !advanced && '-rotate-90')}
              />
              {copy.models.advanced}
            </Button>
          }
        />
        <CollapsibleContent className="flex flex-col gap-2.5 px-4 pb-4">
          <Label className="flex items-center gap-2 text-sm font-normal">
            <Checkbox
              checked={picks.attempts === 3}
              onCheckedChange={(v) => setPicks({ ...picks, attempts: v ? 3 : 1 })}
            />
            {copy.models.attempts}
          </Label>
          <p className="text-xs text-muted-foreground">{copy.models.limits}</p>
        </CollapsibleContent>
      </Collapsible>
    </Panel>
  )
}
