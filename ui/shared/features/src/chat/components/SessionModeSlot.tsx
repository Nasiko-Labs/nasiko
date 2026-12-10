/**
 * The session-mode picker in a chat's composer, for a conversation with a platform harness agent and for
 * nothing else: every other agent's chat has no modes, so it asks the server nothing and draws nothing.
 *
 * The picker confirms a pick through `useAnnounce`; here that is the chat's own live region (the only one on this
 * page, `announce.ts`), so a screen reader hears the pick without a second region.
 */
import { AnnounceContext } from '@nasiko/ui/composites/announce'
import type { Agent } from '@nasiko/features/agents/types'
import { isSessionAgent } from '@nasiko/features/agents/status'
import { SessionModePicker } from '@nasiko/features/session-modes/SessionModePicker'
import { announce } from '../announce'

export function SessionModeSlot({
  agent,
  sessionId,
  runningMode,
}: {
  agent: Agent | undefined
  sessionId: string
  /** The mode the session's running turn runs in, so a pick made during it says it waits for the next message. */
  runningMode?: string | null
}) {
  if (!agent || !isSessionAgent(agent)) return null
  return (
    <AnnounceContext.Provider value={announce}>
      <SessionModePicker sessionId={sessionId} className="min-w-0" runningMode={runningMode} />
    </AnnounceContext.Provider>
  )
}
