/**
 * The launcher's mode chip, in the query box beside the coding agent: what the new session runs in from its first turn
 * (`POST /api/sessions` `mode`, as `agent:<id>`; the session-modes section of oss/docs/HARNESS_SESSIONS.md), one of the
 * harness's own modes. With the person's harness agent for the picked harness already there (the agents directory or a
 * listed session names it: `ownHarnessAgent`), it is Chat's `NewSessionModePicker`, which reads the modes that agent
 * offers (`GET /api/harness-agents/{id}/modes`). Before a first session there is no agent to ask, so it is the same
 * `ModeSelector` over the modes the harness catalog lists for it (`firstSessionModes`): every one pickable, since the
 * agent a first session creates has approvals off and no cap, with the harness's default chosen. The server still
 * checks the pick when the session opens. Nothing is sent until the person picks (`picked` stays null).
 */
import { AnnounceContext } from '@nasiko/ui/composites/announce'
import { Skeleton } from '@nasiko/ui/primitives/skeleton'
import { useAgentsDirectory } from '@nasiko/features/agents/api'
import { announce } from '@nasiko/features/chat/announce'
import {
  codingSessionRows,
  useCodingSessions,
  type Harness,
} from '@nasiko/features/chat/coding/api'
import { ModeSelector } from '@nasiko/features/session-modes/ModeSelector'
import { NewSessionModePicker } from '@nasiko/features/session-modes/NewSessionModePicker'
import { copy as modeCopy } from '@nasiko/features/session-modes/copy'
import {
  firstSessionModes,
  hasModes,
  nameOfKey,
  withPick,
} from '@nasiko/features/session-modes/logic'
import { copy } from '../copy'
import { ownHarnessAgent } from '../logic'

export function ModePick({
  harness,
  picked,
  onPick,
}: {
  /** The picked harness, as the catalog lists it (`GET /api/harnesses`), with its own modes. */
  harness: Harness
  /** The person's pick for this harness (`agent:<id>`); null until they pick. */
  picked: string | null
  onPick(mode: string): void
}) {
  const directory = useAgentsDirectory()
  const sessions = useCodingSessions()
  const agentId = ownHarnessAgent(harness.id, directory.data, codingSessionRows(sessions.data))

  if (agentId)
    return (
      // The picker confirms a pick through the page's one live region, as it does in Chat.
      <AnnounceContext.Provider value={announce}>
        <NewSessionModePicker agentId={agentId} picked={picked} onPick={onPick} />
      </AnnounceContext.Provider>
    )

  // The directory may still name an agent: wait for it rather than offer a choice that then changes.
  if (directory.isPending)
    return (
      <Skeleton aria-busy className="h-8 w-24 rounded-full motion-reduce:animate-none">
        <span className="sr-only">{copy.start.modesLoading}</span>
      </Skeleton>
    )

  const offered = firstSessionModes(harness.modes ?? [])
  // A harness the catalog lists no modes for (an older server): the session opens in its default, with nothing to pick.
  if (!hasModes(offered)) return null
  return (
    <ModeSelector
      modes={picked === null ? offered : withPick(offered, picked)}
      onPick={(key) => {
        onPick(key)
        announce(modeCopy.picked(nameOfKey(key, offered)))
      }}
    />
  )
}
