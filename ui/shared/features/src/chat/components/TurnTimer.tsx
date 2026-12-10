/**
 * The row under a coding turn's message: how long it has worked ("Working for 1m 23s", ticking) and, once it is over,
 * how it ended ("Worked for 2m 13s", "You stopped after 42s", "Failed after 12s"), folding the turn's work log under
 * it: open while the turn runs, folded once it ends, unless the person chose. With no work log it is a plain line.
 * Only its time ticks (`useNow`), never the turn around it.
 *
 * After T3 Code's working row and folded turn (MIT, Copyright (c) 2026 T3 Tools Inc.; `TimelineWorkGroupRows.tsx`),
 * rebuilt on this app's primitives.
 */
import type { ReactNode } from 'react'
import { ChevronRight } from 'lucide-react'
import { Button } from '@nasiko/ui/primitives/button'
import {
  Collapsible,
  CollapsibleContent,
  CollapsibleTrigger,
} from '@nasiko/ui/primitives/collapsible'
import { turnTimeLabel, type TurnTime } from '../codingLog'
import { copy } from '../copy'
import { useNow } from '../hooks'
import { tuning } from '../tuning'

/** The row's words. Running with a start, it re-reads the clock each second; otherwise it is still. */
function TimeLabel({
  time,
  since,
  ms,
  now: fixed,
}: {
  time: TurnTime
  since?: number
  ms?: number
  now?: number
}) {
  const ticking = time === 'running' && since !== undefined
  // A fixed clock stops the tick: a turn that is over, or one picked up mid-way, shows no running time.
  const now = useNow(tuning.TURN_CLOCK_MS, ticking ? fixed : 0)
  const label = turnTimeLabel(time, ticking ? now - since : ms)
  if (time !== 'running') return <span>{label}</span>
  // Its words change every second: a screen reader is given the steady "Working…" instead.
  return (
    <>
      <span aria-hidden className="tabular-nums">
        {label}
      </span>
      <span className="sr-only">{copy.coding.turnTime.running.plain}</span>
    </>
  )
}

export function TurnTimer({
  time,
  since,
  ms,
  now,
  open,
  onOpenChange,
  children,
}: {
  time: TurnTime
  /** While it runs: when it started, if known (a turn picked up mid-way has no honest start). */
  since?: number
  /** Once it is over: how long it ran, if known. */
  ms?: number
  /** A fixed clock (tests). */
  now?: number
  open: boolean
  onOpenChange(open: boolean): void
  /** The turn's work log; without one the row is a plain line. */
  children?: ReactNode
}) {
  const label = <TimeLabel time={time} since={since} ms={ms} now={now} />
  if (!children)
    return (
      <p
        className="flex min-h-8 items-center px-2 text-sm text-muted-foreground"
        data-testid="turn-timer"
        data-time={time}
      >
        {label}
      </p>
    )
  return (
    <Collapsible open={open} onOpenChange={onOpenChange}>
      <CollapsibleTrigger
        render={
          <Button
            variant="ghost"
            className="group/row h-auto min-h-8 justify-start gap-1 px-2 py-1 text-sm font-normal text-muted-foreground pointer-coarse:min-h-11"
            data-testid="turn-timer"
            data-time={time}
          />
        }
      >
        {label}
        <ChevronRight
          className="size-4 shrink-0 transition-transform group-data-panel-open/row:rotate-90 motion-reduce:transition-none"
          aria-hidden
        />
      </CollapsibleTrigger>
      <CollapsibleContent>
        <div className="pt-1">{children}</div>
      </CollapsibleContent>
    </Collapsible>
  )
}
