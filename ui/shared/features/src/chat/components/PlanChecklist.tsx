/**
 * A harness session's plan: the agent's checklist, with how far along it is. The server sends the
 * whole list every time it changes, so this draws whatever it is given. Each entry says its state in
 * words (for a screen reader) as well as by icon.
 */
import { Circle, CircleCheck, Loader2 } from 'lucide-react'
import { Badge } from '@nasiko/ui/primitives/badge'
import { Progress } from '@nasiko/ui/primitives/progress'
import { cn } from '@nasiko/ui/lib/utils'
import type { PlanEntry } from '../codingEvents'
import { copy } from '../copy'
import { keyed } from '../keyed'

function EntryIcon({ status }: { status: string }) {
  if (status === 'completed') return <CircleCheck className="size-4 text-success" aria-hidden />
  if (status === 'in_progress')
    return <Loader2 className="size-4 animate-spin motion-reduce:animate-none" aria-hidden />
  return <Circle className="size-4 text-muted-foreground" aria-hidden />
}

export function PlanChecklist({ entries }: { entries: PlanEntry[] }) {
  if (!entries.length) return null
  const done = entries.filter((entry) => entry.status === 'completed').length
  const progress = copy.coding.planProgress(done, entries.length)
  return (
    <section
      aria-label={copy.coding.plan}
      className="space-y-2 rounded-lg border bg-muted/20 p-3 text-sm"
      data-testid="plan-checklist"
    >
      <div className="flex items-center justify-between gap-2">
        <h3 className="font-medium">{copy.coding.plan}</h3>
        <span className="text-xs text-muted-foreground tabular-nums">{progress}</span>
      </div>
      <Progress value={done} max={entries.length} aria-label={progress} className="h-1.5" />
      <ul className="space-y-1.5">
        {keyed(entries, 'e').map((entry) => (
          <li key={entry.key} className="flex items-start gap-2">
            <span className="mt-0.5 shrink-0">
              <EntryIcon status={entry.status} />
            </span>
            <span className="sr-only">
              {copy.coding.planStatus[entry.status] ?? entry.status}:{' '}
            </span>
            <span
              className={cn(
                'min-w-0 flex-1',
                entry.status === 'completed' && 'text-muted-foreground',
              )}
            >
              {entry.content}
            </span>
            {entry.priority === 'high' ? (
              <Badge variant="warning">{copy.coding.highPriority}</Badge>
            ) : null}
          </li>
        ))}
      </ul>
    </section>
  )
}
