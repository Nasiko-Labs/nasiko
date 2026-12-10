/**
 * The connected session-mode picker: reads a harness session's modes (its harness's own), picks one for its next turn,
 * and shows the pick as soon as it is asked for (rolled back with a toast when the server refuses). A session the server
 * has no modes for (a bare 404: an older server, or a session that is not a harness session), or whose harness has none
 * of its own, shows nothing.
 *
 * Confirmation is spoken through the host page's one live region (`useAnnounce`), never a second one of its own.
 */
import { RotateCw } from 'lucide-react'
import { toast } from 'sonner'
import { ApiError } from '@nasiko/data-access/client'
import { useAnnounce } from '@nasiko/ui/composites/announce'
import { cn } from '@nasiko/ui/lib/utils'
import { Button } from '@nasiko/ui/primitives/button'
import { Skeleton } from '@nasiko/ui/primitives/skeleton'
import { useSessionModes, useSetSessionMode } from './api'
import { copy } from './copy'
import { hasModes, nameOfKey, nextTurnNote, pickFailedText, warningTexts, withPick } from './logic'
import { ModeSelector, ModeWarnings } from './ModeSelector'

export function SessionModePicker({
  sessionId,
  className,
  runningMode,
}: {
  sessionId: string
  className?: string
  /** The level of the session's running turn (`plan`…`auto`); absent or null when none runs or it hasn't said. */
  runningMode?: string | null
}) {
  const query = useSessionModes(sessionId)
  const announce = useAnnounce()
  const set = useSetSessionMode(sessionId, (error) => toast.error(pickFailedText(error)))

  if (query.isPending)
    return (
      <Skeleton
        aria-busy
        className={cn('h-8 w-28 rounded-full motion-reduce:animate-none', className)}
      >
        <span className="sr-only">{copy.loading}</span>
      </Skeleton>
    )
  if (query.isError) {
    if (query.error instanceof ApiError && query.error.status === 404) return null
    return (
      <div className={cn('flex items-center gap-2 text-sm', className)}>
        {copy.loadFailed}
        <Button
          size="xs"
          variant="outline"
          className="pointer-coarse:min-h-11"
          onClick={() => void query.refetch()}
        >
          <RotateCw aria-hidden /> {copy.retry}
        </Button>
      </div>
    )
  }

  const modes = query.data
  if (!hasModes(modes)) return null
  // While a save runs the picker shows what was asked; after it (success or failure) the refetched view decides.
  const shown =
    set.isPending && set.variables !== undefined ? withPick(modes, set.variables) : modes
  const note = nextTurnNote(shown, runningMode)
  return (
    <div className={cn('flex min-w-0 flex-col gap-1.5', className)}>
      <div className="flex min-w-0 items-center gap-2">
        <ModeSelector
          modes={shown}
          saving={set.isPending}
          onPick={(key) =>
            set.mutate(key, { onSuccess: () => announce(copy.picked(nameOfKey(key, modes))) })
          }
        />
        {note ? (
          <span
            className="min-w-0 truncate text-xs text-muted-foreground"
            title={note}
            data-testid="mode-next-turn"
          >
            {note}
          </span>
        ) : null}
      </div>
      <ModeWarnings warnings={warningTexts(modes.warnings)} />
    </div>
  )
}
