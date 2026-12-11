/**
 * A harness session's plan as a task card: "Tasks 3/7", folded to the step it is on (the one in progress, else the
 * first still to do), opening onto every step: done ones muted with a check, the one in progress with a dot, the rest
 * an empty circle. The count turns the success colour when every step is done. The server sends the whole list each
 * time it changes, so this draws whatever it is given. Each step says its state in words (for a screen reader) as well
 * as by icon.
 *
 * After T3 Code's task list (MIT, Copyright (c) 2026 T3 Tools Inc.; `ThreadDetailsTasks.tsx`), drawn as AI Elements'
 * Plan on the shared `Trace`: folded, the step it is on sits under the same hairline the open list does.
 */
import { useState } from 'react'
import { Check, Circle, CircleDot, ListTodo } from 'lucide-react'
import { Badge } from '@nasiko/ui/primitives/badge'
import {
  TraceCollapsible,
  TraceCollapsibleContent,
  TraceCollapsibleTrigger,
  TraceDescription,
  TraceIcon,
  TraceLine,
  TraceTitle,
} from '@nasiko/ui/primitives/trace'
import { cn } from '@nasiko/ui/lib/utils'
import type { PlanEntry } from '../codingEvents'
import { copy } from '../copy'
import { keyed } from '../keyed'

function EntryIcon({ status }: { status: string }) {
  if (status === 'completed') return <Check className="text-success" />
  if (status === 'in_progress') return <CircleDot className="text-foreground" />
  return <Circle />
}

/** One step: its state by icon and in words; the one in progress in the text colour, the ones to come faded. */
function Step({ entry, priority }: { entry: PlanEntry; priority: boolean }) {
  return (
    <li>
      <TraceLine
        status={entry.status === 'pending' ? 'pending' : undefined}
        className={cn('items-start py-1.5', entry.status === 'in_progress' && 'text-foreground')}
      >
        <TraceIcon className="mt-0.5">
          <EntryIcon status={entry.status} />
        </TraceIcon>
        <span className="min-w-0 flex-1 break-words">
          <span className="sr-only">{copy.coding.planStatus[entry.status] ?? entry.status}: </span>
          {entry.content}
        </span>
        {priority && entry.priority === 'high' ? (
          <Badge variant="warning">{copy.coding.highPriority}</Badge>
        ) : null}
      </TraceLine>
    </li>
  )
}

/** The hairline-indented list a step hangs from, as `TraceCollapsibleContent` draws it. */
const HANGING = 'mb-1 ml-[calc(--spacing(2)-1px)] border-l pl-4'

export function PlanChecklist({ entries }: { entries: PlanEntry[] }) {
  const [open, setOpen] = useState(false)
  if (!entries.length) return null
  const done = entries.filter((entry) => entry.status === 'completed').length
  const allDone = done === entries.length
  const steps = keyed(entries, 'e')
  const current =
    steps.find((entry) => entry.status === 'in_progress') ??
    steps.find((entry) => entry.status === 'pending')
  return (
    <section aria-label={copy.coding.tasks} data-testid="plan-checklist">
      <TraceCollapsible open={open} onOpenChange={setOpen}>
        <TraceCollapsibleTrigger
          aria-label={`${copy.coding.tasks}, ${copy.coding.planProgress(done, entries.length)}`}
        >
          <TraceLine>
            <TraceIcon>
              <ListTodo />
            </TraceIcon>
            <TraceTitle>{copy.coding.tasks}</TraceTitle>
            <TraceDescription className={cn(allDone && 'text-success')}>
              {copy.coding.tasksCount(done, entries.length)}
            </TraceDescription>
          </TraceLine>
        </TraceCollapsibleTrigger>
        <TraceCollapsibleContent>
          <ul>
            {steps.map((entry) => (
              <Step key={entry.key} entry={entry} priority />
            ))}
          </ul>
        </TraceCollapsibleContent>
      </TraceCollapsible>
      {open ? null : (
        <ul className={HANGING}>
          {current ? (
            <Step entry={current} priority={false} />
          ) : (
            <li>
              <TraceLine>{copy.coding.allDone}</TraceLine>
            </li>
          )}
        </ul>
      )}
    </section>
  )
}
