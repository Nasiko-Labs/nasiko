/**
 * The session-mode picker on a new chat (`/chat?agent=`), for the user's own harness agent and nothing else: before the
 * first message there is no session, so the pick is held by the New chat view and sent with the create. Every other
 * agent's new chat asks the server nothing and draws nothing.
 *
 * Like `SessionModeSlot`, the picker confirms a pick through the chat's own live region.
 */
import { AnnounceContext } from '@nasiko/ui/composites/announce'
import type { Agent } from '@nasiko/features/agents/types'
import { isSessionAgent } from '@nasiko/features/agents/status'
import { NewSessionModePicker } from '@nasiko/features/session-modes/NewSessionModePicker'
import { announce } from '../announce'

export function NewSessionModeSlot({
  agent,
  picked,
  onPick,
}: {
  agent: Agent | undefined
  picked: string | null
  onPick(mode: string): void
}) {
  if (!agent || !isSessionAgent(agent)) return null
  return (
    <AnnounceContext.Provider value={announce}>
      <NewSessionModePicker
        agentId={agent.id}
        picked={picked}
        onPick={onPick}
        className="min-w-0"
      />
    </AnnounceContext.Provider>
  )
}
