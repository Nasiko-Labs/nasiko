/**
 * What Code's Files panel needs from Chat about a coding session: the files its turns changed, as the turns' "Changes"
 * showed them (each file's diff against `HEAD`, `codingEvents.ts` `changedFiles`), and whether a turn is running there
 * now. The server stores none of a turn's events (HARNESS_SESSIONS.md "Diffs in the stream"), so the changes are what
 * this tab saw: the live turn's, and the turns it remembers (`codingMemory.ts`); a reload starts with none.
 */
import { historyPages, useChatHistory } from '../api'
import { changedFiles, type FileDiff } from '../codingEvents'
import { useRememberedCoding } from '../codingMemory'
import { useChatRegistry, useLiveTurn } from '../registry'
import { isLivePhase } from '../turnMachine'
import { useCodingSession } from './api'

export type { FileDiff }

export interface SessionChanges {
  /** One entry per path, the newest turn's diff of it first in importance: later turns replace earlier ones. */
  files: FileDiff[]
  /** A turn runs on the session now: this tab's, or one the server names (`running_turn_id`: another tab, the CLI). */
  working: boolean
}

/**
 * The session's changed files and whether a turn runs on it. Each turn's `changes` already merges its events by path
 * (a path git no longer reports is dropped), so the session's list is its turns' lists, oldest first, a later turn's
 * entry for a path replacing an earlier one's.
 */
export function useSessionChanges(userId: string, sessionId: string): SessionChanges {
  const registry = useChatRegistry(userId)
  const live = useLiveTurn(registry, sessionId)
  const history = useChatHistory(sessionId)
  const remembered = useRememberedCoding()
  const session = useCodingSession(sessionId)
  // The user messages in the order they were sent (pages come newest first; a page's rows oldest first).
  const userIds = historyPages(history.data)
    .toReversed()
    .flatMap((p) => p.data)
    .filter((m) => m.role === 'user')
    .map((m) => m.id)
  const byPath = new Map<string, FileDiff>()
  const add = (files: FileDiff[]) => {
    for (const file of files) {
      byPath.delete(file.path)
      byPath.set(file.path, file)
    }
  }
  for (const id of userIds) {
    const coding = Object.hasOwn(remembered, id) ? remembered[id] : undefined
    if (coding) add(changedFiles(coding))
  }
  const liveNow = !!live?.coding && isLivePhase(live.phase)
  if (live?.coding) add(changedFiles(live.state.coding))
  return {
    files: [...byPath.values()],
    working: liveNow || !!session.data?.running_turn_id,
  }
}
