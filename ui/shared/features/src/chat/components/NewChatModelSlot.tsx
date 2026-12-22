/**
 * The model and effort control on a new chat (`/chat`), before the chat exists: it reads what a chat with this agent
 * (or with none chosen, for the orchestrator) may pick, and the pick is held by the New chat view and sent with the
 * create call (`POST /api/chat/sessions` `model`, `effort`), so the first turn already runs on it.
 *
 * Shows nothing while loading or when the read fails: the chat still works on the defaults, and the control appears
 * on the open chat.
 */
import { AnnounceContext, useAnnounce } from '@nasiko/ui/composites/announce'
import { announce } from '../announce'
import { useNewChatModel } from '../api'
import { savedText, withChange } from '../modelPick'
import { ChatModelControl } from './ChatModelSlot'

export interface PickedModel {
  model: string | null
  effort: string | null
}

export function NewChatModelSlot({
  agentId,
  picked,
  onPick,
}: {
  /** Null: no agent is chosen, the orchestrator picks one per message. */
  agentId: string | null
  picked: PickedModel
  onPick(next: PickedModel): void
}) {
  return (
    <AnnounceContext.Provider value={announce}>
      <HeldPick agentId={agentId} picked={picked} onPick={onPick} />
    </AnnounceContext.Provider>
  )
}

function HeldPick({
  agentId,
  picked,
  onPick,
}: {
  agentId: string | null
  picked: PickedModel
  onPick(next: PickedModel): void
}) {
  const query = useNewChatModel(agentId)
  const speak = useAnnounce()
  if (!query.data) return null

  const view = query.data
  return (
    <ChatModelControl
      view={withChange(view, picked)}
      keepsOwn={agentId === null}
      onPick={(change) => {
        onPick({ ...picked, ...change })
        speak(savedText(view, change))
      }}
    />
  )
}
