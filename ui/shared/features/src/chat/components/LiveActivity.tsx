/**
 * The one line at the end of a running coding turn saying what the agent does now: "Starting Codex…" while its sandbox
 * starts, "Waiting for your approval", "Thinking" (with the end of its thinking above, muted), the call it runs in the
 * work log's words ("Running npm test"), what a subagent that acted last does, by its title ("Scout the host: Running
 * uname -a"), or "Working". A light band sweeps across the words while it works
 * (`--animate-shimmer`, still under reduced motion, and never while it waits for a person); the turn's time joins it
 * once the turn is slow. Only that time ticks (`useNow`). Not a live region: the page's announcer is the only one.
 *
 * After T3 Code's live activity row (MIT, Copyright (c) 2026 T3 Tools Inc.; `TimelineWorkGroupRows.tsx`), rebuilt on
 * this app's tokens.
 */
import { Brain, Loader2, ShieldQuestion } from 'lucide-react'
import { cn } from '@nasiko/ui/lib/utils'
import { liveActivity, thoughtTail, toolKind, toolLabel, type ActivityNow } from '../codingLog'
import { copy } from '../copy'
import { useNow } from '../hooks'
import type { LiveTurn } from '../turnRegistry'
import { tuning } from '../tuning'
import { KindIcon } from './ToolCallList'

/** The words drawn through a gradient that the shimmer moves; plain muted text at rest. */
const SHIMMER =
  'animate-shimmer bg-linear-to-r from-muted-foreground from-40% via-foreground via-50% to-muted-foreground to-60% bg-size-[300%_100%] bg-clip-text text-transparent motion-reduce:animate-none'

const SPIN = 'size-4 shrink-0 animate-spin motion-reduce:animate-none'

/** The turn's time, once it has run long enough to be worth saying; the only part that ticks. */
function Elapsed({ since, now: fixed }: { since: number; now?: number }) {
  const now = useNow(tuning.TURN_CLOCK_MS, fixed)
  const ms = now - since
  return ms >= tuning.SLOW_MS ? (
    <span className="shrink-0 tabular-nums">{copy.coding.clock(ms)}</span>
  ) : null
}

/** What `doing` says, a subagent's by its title. */
function activityWords(doing: ActivityNow): string {
  switch (doing.kind) {
    case 'asking':
      return copy.coding.nowAsking
    case 'thinking':
      return copy.coding.nowThinking
    case 'tool':
      return toolLabel(doing.tool)
    case 'subagent':
      return copy.coding.nowSubagent(doing.title, activityWords(doing.now))
    case 'working':
      return copy.coding.nowWorking
  }
}

/** The agent's own act, or the act of the subagent that acted last: what the icon and the thinking above show. */
const actOf = (doing: ActivityNow): ActivityNow => (doing.kind === 'subagent' ? doing.now : doing)

export function LiveActivity({
  live,
  harness,
  asking,
  now,
}: {
  live: LiveTurn
  /** The harness's display name, for "Starting Codex…". */
  harness?: string
  /** A person is being asked to approve a call of this turn. */
  asking: boolean
  now?: number
}) {
  const coding = live.state.coding
  const starting =
    live.state.sandbox === 'starting'
      ? harness
        ? copy.phaseStartingHarness(harness)
        : copy.phaseStartingSession
      : live.phase === 'creating'
        ? copy.phaseStarting
        : null
  const whole = starting ? null : liveActivity(coding, asking)
  const label = starting ?? (whole ? activityWords(whole) : copy.coding.nowWorking)
  const doing = whole ? actOf(whole) : null
  const thoughts = whole?.kind === 'subagent' ? whole.thoughts : coding.thoughts
  const thought = doing?.kind === 'thinking' ? thoughtTail(thoughts) : ''
  const waiting = doing?.kind === 'asking'
  return (
    <div className="space-y-1" data-testid="turn-working">
      {thought ? (
        <p
          className="pl-6 text-sm whitespace-pre-wrap text-muted-foreground"
          data-testid="turn-thought"
        >
          {thought}
        </p>
      ) : null}
      <div className="flex min-w-0 items-center gap-2 text-sm text-muted-foreground">
        {waiting ? (
          <ShieldQuestion className="size-4 shrink-0 text-warning" aria-hidden />
        ) : doing?.kind === 'thinking' ? (
          <Brain className="size-4 shrink-0" aria-hidden />
        ) : doing?.kind === 'tool' ? (
          <KindIcon kind={toolKind(doing.tool)} />
        ) : (
          <Loader2 className={SPIN} aria-hidden />
        )}
        <span className={cn('min-w-0 truncate', !waiting && SHIMMER)}>{label}</span>
        <Elapsed since={live.startedAt} now={now} />
      </div>
    </div>
  )
}
