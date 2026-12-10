/**
 * A harness session's plan as a task card: "Tasks 3/7", folded to the step it is on (the one in progress, else the
 * first still to do), opening onto every step: done ones muted with a check, the one in progress with a dot, the rest
 * an empty circle. The count turns the success colour when every step is done. The server sends the whole list each
 * time it changes, so this draws whatever it is given. Each step says its state in words (for a screen reader) as well
 * as by icon.
 *
 * After T3 Code's task list (MIT, Copyright (c) 2026 T3 Tools Inc.; `ThreadDetailsTasks.tsx`), rebuilt on this app's
 * primitives.
 */
import { useState } from 'react'
import { ChevronRight, Check, Circle, CircleDot } from 'lucide-react'
import { Badge } from '@nasiko/ui/primitives/badge'
import { Button } from '@nasiko/ui/primitives/button'
import { cn } from '@nasiko/ui/lib/utils'
import type { PlanEntry } from '../codingEvents'
import { copy } from '../copy'
import { keyed } from '../keyed'

function EntryIcon({ status }: { status: string }) {
  if (status === 'completed') return <Check className="size-4 text-success" aria-hidden />
  if (status === 'in_progress') return <CircleDot className="size-4 text-foreground" aria-hidden />
  return <Circle className="size-4 text-muted-foreground" aria-hidden />
}

export function PlanChecklist({ entries }: { entries: PlanEntry[] }) {
  const [open, setOpen] = useState(false)
  if (!entries.length) return null
  const done = entries.filter((entry) => entry.status === 'completed').length
  const allDone = done === entries.length
  const steps = keyed(entries, 'e')
  const current =
    steps.find((entry) => entry.status === 'in_progress') ??
    steps.find((entry) => entry.status === 'pending')
  const shown = open ? steps : current ? [current] : []
  return (
    <section
      aria-label={copy.coding.tasks}
      className="rounded-lg border bg-card text-sm"
      data-testid="plan-checklist"
    >
      <Button
        variant="ghost"
        className="h-auto min-h-8 w-full justify-start gap-2 rounded-lg px-3 py-1.5 text-left pointer-coarse:min-h-11"
        aria-expanded={open}
        aria-label={`${copy.coding.tasks}, ${copy.coding.planProgress(done, entries.length)}`}
        onClick={() => setOpen(!open)}
      >
        <span className="font-medium">{copy.coding.tasks}</span>
        <span
          className={cn(
            'flex-1 text-xs tabular-nums',
            allDone ? 'text-success' : 'text-muted-foreground',
          )}
        >
          {copy.coding.tasksCount(done, entries.length)}
        </span>
        <ChevronRight
          className={cn(
            'size-4 shrink-0 text-muted-foreground transition-transform motion-reduce:transition-none',
            open && 'rotate-90',
          )}
          aria-hidden
        />
      </Button>
      <ul className="space-y-1 px-3 pb-2">
        {!open && !current ? (
          <li className="pl-6 text-muted-foreground">{copy.coding.allDone}</li>
        ) : null}
        {shown.map((entry) => (
          <li key={entry.key} className="flex items-start gap-2">
            <span className="mt-0.5 shrink-0">
              <EntryIcon status={entry.status} />
            </span>
            <span
              className={cn(
                'min-w-0 flex-1 break-words',
                entry.status === 'completed' && 'text-muted-foreground',
              )}
            >
              <span className="sr-only">
                {copy.coding.planStatus[entry.status] ?? entry.status}:{' '}
              </span>
              {entry.content}
            </span>
            {open && entry.priority === 'high' ? (
              <Badge variant="warning">{copy.coding.highPriority}</Badge>
            ) : null}
          </li>
        ))}
      </ul>
    </section>
  )
}
