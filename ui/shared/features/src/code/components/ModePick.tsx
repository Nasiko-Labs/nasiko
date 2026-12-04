/**
 * The launcher's mode chip, in the query box beside the coding agent: what the new session runs in from its first turn
 * (`POST /api/sessions` `mode`; the session-modes section of oss/docs/HARNESS_SESSIONS.md). With the person's harness
 * agent for the picked harness already there (the agents directory or a listed session names it: `ownHarnessAgent`),
 * it is Chat's `NewSessionModePicker`, which reads the modes that agent offers (`GET /api/harness-agents/{id}/modes`).
 * Before a first session there is no agent to ask, so it is the same `ModeSelector` over what a new agent offers: Ask
 * by default, Auto held back, since the agent a first session creates has no cap set and allows at most Auto-edit
 * until an administrator raises it (sessions/modes.rs `DEFAULT_PICK_CEILING`). The server still checks the pick when
 * the session opens. Nothing is sent until the person picks (`picked` stays null).
 */
import { AnnounceContext } from '@nasiko/ui/composites/announce'
import { Skeleton } from '@nasiko/ui/primitives/skeleton'
import { useAgentsDirectory } from '@nasiko/features/agents/api'
import { announce } from '@nasiko/features/chat/announce'
import { codingSessionRows, useCodingSessions } from '@nasiko/features/chat/coding/api'
import { ModeSelector } from '@nasiko/features/session-modes/ModeSelector'
import { NewSessionModePicker } from '@nasiko/features/session-modes/NewSessionModePicker'
import { copy as modeCopy } from '@nasiko/features/session-modes/copy'
import { nameOfKey, withPick } from '@nasiko/features/session-modes/logic'
import { SESSION_MODES, type SessionModes } from '@nasiko/features/session-modes/types'
import { copy } from '../copy'
import { ownHarnessAgent } from '../logic'

/** What a new harness agent offers (sessions/modes.rs: `DEFAULT_MODE` Ask, `DEFAULT_PICK_CEILING` Auto-edit). */
const NEW_AGENT_MODES: SessionModes = {
  desired: null,
  effective: 'ask',
  ceiling: 'auto_edit',
  canonical: SESSION_MODES.map((mode) =>
    mode === 'auto'
      ? { mode, enabled: false, reason: 'above_ceiling' }
      : { mode, enabled: true, reason: null },
  ),
  agent_modes: [],
  current_agent_mode_id: null,
  warnings: [],
}

export function ModePick({
  harnessId,
  picked,
  onPick,
}: {
  harnessId: string
  /** The person's pick for this harness; null until they pick. */
  picked: string | null
  onPick(mode: string): void
}) {
  const directory = useAgentsDirectory()
  const sessions = useCodingSessions()
  const agentId = ownHarnessAgent(harnessId, directory.data, codingSessionRows(sessions.data))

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

  return (
    <ModeSelector
      modes={picked === null ? NEW_AGENT_MODES : withPick(NEW_AGENT_MODES, picked)}
      onPick={(key) => {
        onPick(key)
        announce(modeCopy.picked(nameOfKey(key, NEW_AGENT_MODES)))
      }}
    />
  )
}
