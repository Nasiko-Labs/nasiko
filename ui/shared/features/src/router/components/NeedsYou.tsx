/**
 * "Needs you" (needs.ts): the short list above the tabs of what is waiting for the viewer, each row with the one
 * action that settles it. Hidden when there is nothing.
 */
import { AlertTriangle, CircleDollarSign, Plug, Wrench, type LucideIcon } from 'lucide-react'
import { relTime } from '@nasiko/features/agents/format'
import { Button } from '@nasiko/ui/primitives/button'
import { copy } from '../copy'
import type { Need } from '../needs'

export function NeedsYou({
  needs,
  onUseProvider,
  onDismiss,
  onChangeRouting,
  onSeeProvider,
}: {
  needs: readonly Need[]
  onUseProvider: (provider: string, model: string) => void
  onDismiss: (providerId: string) => void
  onChangeRouting: (agentId: string) => void
  onSeeProvider: () => void
}) {
  if (!needs.length) return null
  return (
    <section
      aria-labelledby="router-needs-h"
      className="rounded-lg border border-warning/40 bg-warning/5 text-sm"
    >
      <h2
        id="router-needs-h"
        className="flex items-center gap-2 border-b border-warning/40 px-4 py-2.5 font-medium"
      >
        <AlertTriangle className="size-4 text-warning" aria-hidden />
        {copy.needs.title(needs.length)}
      </h2>
      <ul className="divide-y divide-warning/30">
        {needs.map((n) => (
          <li key={n.id} className="flex flex-wrap items-center gap-x-4 gap-y-2 px-4 py-3">
            <Item
              need={n}
              onUseProvider={onUseProvider}
              onDismiss={onDismiss}
              onChangeRouting={onChangeRouting}
              onSeeProvider={onSeeProvider}
            />
          </li>
        ))}
      </ul>
    </section>
  )
}

function Item({
  need,
  onUseProvider,
  onDismiss,
  onChangeRouting,
  onSeeProvider,
}: {
  need: Need
  onUseProvider: (provider: string, model: string) => void
  onDismiss: (providerId: string) => void
  onChangeRouting: (agentId: string) => void
  onSeeProvider: () => void
}) {
  const text = (Icon: LucideIcon, title: string, detail: string) => (
    <div className="flex min-w-0 flex-1 basis-80 gap-2.5">
      <Icon className="mt-0.5 size-4 shrink-0 text-muted-foreground" aria-hidden />
      <div className="min-w-0">
        <p className="font-medium">{title}</p>
        <p className="text-muted-foreground">{detail}</p>
      </div>
    </div>
  )
  const size = { size: 'sm', className: 'pointer-coarse:min-h-11' } as const
  if (need.kind === 'unused-provider') {
    const p = need.provider
    return (
      <>
        {text(
          Plug,
          copy.needs.unusedTitle(p.display_name),
          copy.needs.unusedText(relTime(p.created_at)),
        )}
        <span className="flex gap-2">
          <Button {...size} variant="ghost" onClick={() => onDismiss(p.id)}>
            {copy.needs.dismiss}
          </Button>
          <Button {...size} onClick={() => onUseProvider(p.label, p.default_model ?? '')}>
            {copy.cpReadyUse}
          </Button>
        </span>
      </>
    )
  }
  if (need.kind === 'no-tools')
    return (
      <>
        {text(Wrench, copy.needs.noToolsTitle(need.agent), copy.needs.noToolsText(need.model))}
        <Button {...size} variant="outline" onClick={() => onChangeRouting(need.agentId)}>
          {copy.changeRouting}
        </Button>
      </>
    )
  const p = need.provider
  return (
    <>
      {text(
        CircleDollarSign,
        copy.needs.pricesTitle(p.display_name),
        p.last_pricing_success_at
          ? copy.needs.pricesStale(relTime(p.last_pricing_success_at))
          : copy.needs.pricesNone,
      )}
      <Button {...size} variant="outline" onClick={onSeeProvider}>
        {copy.needs.seeProvider}
      </Button>
    </>
  )
}
