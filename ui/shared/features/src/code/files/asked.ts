/**
 * Which of the panel's next reads the person asked for. A read the panel makes by itself is sent with `auto=1`, which
 * the server serves without counting it as use of the session (an open tab must not keep a session from being suspended
 * to make room). A click that causes a read notes its query key here, and that read takes the note. Never read during
 * render.
 */
import type { QueryKey } from '@tanstack/react-query'
import { tuning } from './tuning'

const asked = new Map<string, number>()

export const noteAsked = (key: QueryKey) => {
  asked.set(JSON.stringify(key), Date.now())
}

/** Whether the person asked for this read of `key`; the note is used up. An old one (the cache answered) is not. */
export const takeAsked = (key: QueryKey) => {
  const id = JSON.stringify(key)
  const at = asked.get(id)
  asked.delete(id)
  return at !== undefined && Date.now() - at < tuning.ASKED_MS
}

/** When each session last heard that the person was typing. */
const typedAt = new Map<string, number>()

/** Whether a keystroke in `sessionId`'s editor is due to be told to the server; if so, it counts as told now. */
export const typingDue = (sessionId: string) => {
  const now = Date.now()
  const last = typedAt.get(sessionId)
  if (last !== undefined && now - last < tuning.TYPING_NOTE_MS) return false
  typedAt.set(sessionId, now)
  return true
}
