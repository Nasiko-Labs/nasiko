/**
 * The session-mode picker on a new chat with a harness agent, before the session exists: it reads the modes a new
 * session on that agent would offer and keeps the pick locally; the first send carries it to the create
 * (`POST /api/chat/sessions` `mode`, as `agent:<id>`), so the first turn already runs in it. Nothing is picked until the
 * user picks: the harness's default shows as chosen meanwhile, as on an existing session that never picked one.
 *
 * Shows nothing while loading fails, the server has no such read (an older server) or the harness has no modes of its
 * own: the session still opens, in the harness's default mode.
 */
import { useAnnounce } from '@nasiko/ui/composites/announce'
import { cn } from '@nasiko/ui/lib/utils'
import { Skeleton } from '@nasiko/ui/primitives/skeleton'
import { useNewSessionModes } from './api'
import { copy } from './copy'
import { hasModes, nameOfKey, warningTexts, withPick } from './logic'
import { ModeSelector, ModeWarnings } from './ModeSelector'

export function NewSessionModePicker({
  agentId,
  picked,
  onPick,
  className,
}: {
  agentId: string
  /** The user's pick so far; null until they pick one. */
  picked: string | null
  onPick(mode: string): void
  className?: string
}) {
  const query = useNewSessionModes(agentId)
  const announce = useAnnounce()

  if (query.isPending)
    return (
      <Skeleton
        aria-busy
        className={cn('h-8 w-28 rounded-full motion-reduce:animate-none', className)}
      >
        <span className="sr-only">{copy.loading}</span>
      </Skeleton>
    )
  if (query.isError || !hasModes(query.data)) return null

  const modes = query.data
  const shown = picked === null ? modes : withPick(modes, picked)
  return (
    <div className={cn('flex min-w-0 flex-col gap-1.5', className)}>
      <ModeSelector
        modes={shown}
        onPick={(key) => {
          onPick(key)
          announce(copy.picked(nameOfKey(key, modes)))
        }}
      />
      <ModeWarnings warnings={warningTexts(modes.warnings)} />
    </div>
  )
}
