/**
 * The Models panel (PRD "Models panel"): models from the connected providers with their prices, the baseline pinned and
 * locked (or, when its provider isn't connected, the choice to connect it or compare against the original sessions),
 * the inflated-score warning before the run, unpriced models shown but disabled, and Advanced.
 */
import { Link } from '@tanstack/react-router'
import { AlertTriangle, ChevronDown, Lock, Plus } from 'lucide-react'
import { useState } from 'react'
import { cn } from '@nasiko/ui/lib/utils'
import { asButton, Button } from '@nasiko/ui/primitives/button'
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
import { Callout, Chip, Panel, SectionLabel } from './parts'
import type { ModelPicks } from './picks'

export function ModelsPanel({
  evalId,
  picks,
  setPicks,
  builders,
}: {
  evalId: string
  picks: ModelPicks
  setPicks: (p: ModelPicks) => void
  builders: readonly string[]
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
  const { baseline, baseline_connected: connected } = models.data
  const toggle = (id: string, on: boolean) => {
    const next = new Set(picks.models)
    if (on) next.add(id)
    else next.delete(id)
    setPicks({ ...picks, models: next })
  }
  const provider = baseline.provider
  return (
    <Panel title={copy.models.title} hint={copy.models.intro}>
      <SectionLabel>{copy.models.baseline}</SectionLabel>
      {connected ? (
        <div className="flex items-start gap-2.5 px-4 pt-2 pb-3">
          <Checkbox checked disabled aria-label={copy.models.baselineLocked} className="mt-0.5" />
          <div className="min-w-0 flex-1">
            <div className="flex items-center gap-2">
              <span className="text-sm font-medium">{baseline.name}</span>
              <Chip tone="line">{copy.models.baseline}</Chip>
            </div>
            <div className="text-xs text-muted-foreground">
              {provider} · {copy.models.price(baseline.input ?? 0, baseline.output ?? 0)}
            </div>
            <p className="mt-2 text-xs">{copy.models.baselineWhy}</p>
          </div>
          <Lock aria-hidden className="size-4 text-muted-foreground" />
        </div>
      ) : (
        <div className="px-4 pt-2 pb-3">
          {picks.baseline === 'original' ? (
            <Callout icon={AlertTriangle} className="text-xs">
              {copy.models.usingOriginal}
              <div className="mt-2">
                <Button
                  size="sm"
                  variant="outline"
                  onClick={() => setPicks({ ...picks, baseline: 'rerun' })}
                >
                  {copy.models.connect(provider)}
                </Button>
              </div>
            </Callout>
          ) : (
            <Callout icon={AlertTriangle} tone="warn" className="text-xs">
              {copy.models.notConnected(provider, baseline.name)}
              <div className="mt-2 flex flex-wrap gap-2">
                <Link to="/router" {...asButton({ size: 'sm' })}>
                  {copy.models.connect(provider)}
                </Link>
                <Button
                  size="sm"
                  variant="outline"
                  onClick={() => setPicks({ ...picks, baseline: 'original' })}
                >
                  {copy.models.useOriginal}
                </Button>
              </div>
            </Callout>
          )}
        </div>
      )}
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
