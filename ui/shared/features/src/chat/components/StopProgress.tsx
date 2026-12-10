/**
 * A coding turn's stop, beside the composer: "Stopping · 4s" from the moment Stop was pressed until the turn ends (the
 * server winds it down and answers `tasks/cancel`, usually within seconds), then, once that has taken
 * FORCE_STOP_AFTER_MS, Force stop. Force stop stops reading the turn here (`registry.forceStop`): a turn holding its
 * session can't be suspended (the server answers 409 `session_busy`), so nothing on this side can end it sooner, and the
 * line after it says so. Only this line ticks (`useNow`): the page's clock never re-renders a turn.
 */
import { Button } from '@nasiko/ui/primitives/button'
import { cn } from '@nasiko/ui/lib/utils'
import { copy } from '../copy'
import { useNow } from '../hooks'
import { tuning } from '../tuning'
import { codingStopping, isLivePhase, type LiveTurn } from '../turnMachine'
import { CHAT_COLUMN, TOUCH } from './turnStyles'

type StopView = Pick<LiveTurn, 'coding' | 'stopped' | 'stoppedAt' | 'forced' | 'phase'>

export function StopProgress({
  live,
  agentName,
  onForceStop,
}: {
  live: StopView | undefined
  /** The harness ("Codex"), in the hint and the note after Force stop. */
  agentName: string
  onForceStop(): void
}) {
  if (live?.coding && live.forced && !isLivePhase(live.phase))
    return (
      <p
        role="note"
        className={cn(CHAT_COLUMN, 'mt-2 text-xs text-muted-foreground')}
        data-testid="turn-force-stopped"
      >
        {copy.forceStopped(agentName)}
      </p>
    )
  if (!codingStopping(live) || live?.stoppedAt === undefined) return null
  return <Stopping since={live.stoppedAt} agentName={agentName} onForceStop={onForceStop} />
}

function Stopping({
  since,
  agentName,
  onForceStop,
}: {
  since: number
  agentName: string
  onForceStop(): void
}) {
  const now = useNow(1000)
  const elapsed = Math.max(0, now - since)
  const offerForce = elapsed >= tuning.FORCE_STOP_AFTER_MS
  return (
    <div
      className={cn(
        CHAT_COLUMN,
        'mt-2 flex flex-wrap items-center gap-x-2 gap-y-1 text-xs text-muted-foreground',
      )}
      data-testid="turn-stopping"
    >
      <span className="tabular-nums">{copy.stoppingFor(Math.floor(elapsed / 1000))}</span>
      {offerForce ? (
        <>
          <Button
            type="button"
            size="xs"
            variant="outline"
            className={TOUCH}
            aria-describedby="turn-force-stop-hint"
            onClick={onForceStop}
          >
            {copy.forceStop}
          </Button>
          <span id="turn-force-stop-hint" className="basis-full">
            {copy.forceStopHint(agentName)}
          </span>
        </>
      ) : null}
    </div>
  )
}
