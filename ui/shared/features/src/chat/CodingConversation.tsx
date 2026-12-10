/**
 * A coding session's conversation, as Code's workspace (`/code/$sessionId`) shows it: Chat's own `SessionView` (the
 * header with its harness, state and repository, the thread with saved tool calls and the live turn, the composer and
 * Stop) on this user's one turn registry, with Code as its home (`ViewProps.code`). Nothing about a turn is Code's.
 */
import type { ReactNode, RefObject } from 'react'
import { useChatRegistry } from './registry'
import type { ChatCarry } from './search'
import { SessionViewMemo } from './SessionView'

export function CodingConversation({
  sessionId,
  userId,
  username,
  search,
  railButton,
  newSessionRef,
  stepper,
  panelButton,
}: {
  sessionId: string
  userId: string
  username?: string
  /** The dev aids every link carries. */
  search: ChatCarry
  /** The phone's button that opens the workspace's rail, at the start of the header; null where the rail shows. */
  railButton: ReactNode
  /** The rail's New session link: focus goes there after a delete. */
  newSessionRef: RefObject<HTMLAnchorElement | null>
  /** Previous/Next through the workspace's rail. */
  stepper: ReactNode
  /** Opens and closes the workspace's side panel (the session's files), at the end of the header's actions. */
  panelButton?: ReactNode
}) {
  const registry = useChatRegistry(userId)
  return (
    <SessionViewMemo
      key={sessionId}
      sessionId={sessionId}
      userId={userId}
      username={username}
      registry={registry}
      search={search}
      railButton={railButton}
      newChatRef={newSessionRef}
      code={{ stepper, panelButton }}
    />
  )
}
