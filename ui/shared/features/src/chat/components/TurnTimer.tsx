/**
 * The row under a coding turn's message: how long it has worked ("Working for 1m 23s", ticking) and, once it is over,
 * how it ended ("Worked for 2m 13s", "You stopped after 42s", "Failed after 12s"), folding the turn's work log under
 * it: open while the turn runs, folded once it ends, unless the person chose. With no work log it is a plain line.
 * Only its time ticks (`useNow`), never the turn around it.
 *
 * After T3 Code's working row and folded turn (MIT, Copyright (c) 2026 T3 Tools Inc.; `TimelineWorkGroupRows.tsx`),
 * drawn as AI Elements' Chain of Thought on the shared `Trace`: an icon for how it ended (a clock while it runs: the
 * live activity line below carries the spinner), the work log indented under a hairline.
 */
import type { ReactNode } from 'react'
import {
  CircleAlert,
  CircleCheck,
  CircleSlash,
  Clock,
  Loader2,
  type LucideIcon,
} from 'lucide-react'
import {
  TraceCollapsible,
  TraceCollapsibleContent,
  TraceCollapsibleTrigger,
  TraceDescription,
  TraceIcon,
  TraceLine,
  TraceTitle,
} from '@nasiko/ui/primitives/trace'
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

const TIME_ICON: Record<TurnTime, LucideIcon> = {
  running: Clock,
  done: CircleCheck,
  stopped: CircleSlash,
  stoppedHere: CircleSlash,
  failed: CircleAlert,
}

export function TurnTimer({
  time,
  since,
  ms,
  now,
  open,
  onOpenChange,
  stillWorking,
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
  /**
   * The reply is in but its subagents still work (a background phase): how many (0 when unknown). The row then says
   * that, spinning, with the reply's time beside it, instead of a "Worked" that reads as finished.
   */
  stillWorking?: number
  /** The turn's work log; without one the row is a plain line. */
  children?: ReactNode
}) {
  const working = stillWorking !== undefined && time === 'done'
  const Icon = TIME_ICON[time]
  const line = working ? (
    <TraceLine status="running">
      <TraceIcon>
        <Loader2 className="animate-spin motion-reduce:animate-none" />
      </TraceIcon>
      <TraceTitle>{copy.coding.stillWorking(stillWorking)}</TraceTitle>
      <TraceDescription>
        {/* Under a second reads as "Replied": "Replied in 0s" says nothing. */}
        {copy.coding.repliedIn(ms === undefined || ms < 1000 ? null : copy.coding.clock(ms))}
      </TraceDescription>
    </TraceLine>
  ) : (
    <TraceLine status={time === 'failed' ? 'error' : undefined}>
      <TraceIcon>
        <Icon />
      </TraceIcon>
      <TraceTitle>
        <TimeLabel time={time} since={since} ms={ms} now={now} />
      </TraceTitle>
    </TraceLine>
  )
  if (!children)
    return (
      <div data-testid="turn-timer" data-time={working ? 'agents' : time}>
        {line}
      </div>
    )
  return (
    <TraceCollapsible open={open} onOpenChange={onOpenChange}>
      <TraceCollapsibleTrigger data-testid="turn-timer" data-time={working ? 'agents' : time}>
        {line}
      </TraceCollapsibleTrigger>
      <TraceCollapsibleContent>{children}</TraceCollapsibleContent>
    </TraceCollapsible>
  )
}
