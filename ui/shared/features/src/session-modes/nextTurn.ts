/** The note a session-mode pick made during a running turn earns: public, for the page that hosts the picker. */
import { useSessionModes } from './api'
import { hasModes, nextTurnNote } from './logic'

/**
 * "Plan from your next message. This turn stays in Manual." while a turn runs in another mode than the one picked, else
 * null. A sentence, so the host shows it on its own line (Chat: the composer's note under the card), not squeezed beside
 * the trigger. Reads the picker's own query, so it asks the server nothing more; `enabled` false asks nothing at all.
 */
export function useNextTurnNote(
  sessionId: string,
  runningMode: string | null | undefined,
  enabled: boolean,
): string | null {
  const modes = useSessionModes(sessionId, enabled).data
  return enabled && modes && hasModes(modes) ? nextTurnNote(modes, runningMode) : null
}
