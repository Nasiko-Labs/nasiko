/**
 * Which of a person's coding sessions have news since they last looked (the list's Finished and Failed): per session,
 * the `last_turn_at` they have seen, recorded while the session is open (`markSeen`, from the workspace). The server's
 * own stamp is kept, never this browser's clock, so a clock that runs ahead or behind can't hide a turn or invent one.
 * Sessions with no record count from `since`, when this browser first kept a record for the person, so nothing reads
 * as new the first time the list shows.
 *
 * In localStorage under the drafts prefix, as the remembered harness (`remember.ts`): every sign-out that clears drafts
 * clears it. A per-viewer convenience: blocked storage keeps it for this page only. Another tab's writes are read back
 * through the `storage` event.
 */
import { useEffect } from 'react'
import { useStore } from 'zustand'
import { createStore } from 'zustand/vanilla'
import { DRAFT_PREFIX } from '@nasiko/app-core/draftKeys'

export interface Seen {
  /** Sessions without a record count from here (ms); Infinity until the record is read. */
  since: number
  /** Per session, the `last_turn_at` seen ('' for a session seen before its first turn ended). */
  seen: Readonly<Record<string, string>>
}

interface SeenState extends Seen {
  user: string | null
}

/** Sessions remembered per person; the oldest record goes first. */
const MAX_SESSIONS = 500

const key = (sub: string) => `${DRAFT_PREFIX}${sub}:meta:codeSeen`
const NOT_READ: Seen = { since: Infinity, seen: {} }
const store = createStore<SeenState>(() => ({ user: null, ...NOT_READ }))

function parse(raw: string | null | undefined): Seen | null {
  if (!raw) return null
  try {
    const v = JSON.parse(raw) as { since?: unknown; seen?: unknown }
    if (typeof v.since !== 'number' || !Number.isFinite(v.since)) return null
    const seen: Record<string, string> = {}
    if (v.seen && typeof v.seen === 'object')
      for (const [id, at] of Object.entries(v.seen as Record<string, unknown>))
        if (typeof at === 'string') seen[id] = at
    return { since: v.since, seen }
  } catch {
    return null
  }
}

function write(sub: string, value: Seen) {
  try {
    globalThis.localStorage?.setItem(key(sub), JSON.stringify(value))
  } catch {
    // Blocked or full storage: kept for this page only.
  }
}

/** The person's record, read once per person; started now (and stored) when there is none. */
function load(sub: string, now: number): SeenState {
  let stored: Seen | null = null
  try {
    stored = parse(globalThis.localStorage?.getItem(key(sub)))
  } catch {
    stored = null
  }
  if (stored) return { user: sub, ...stored }
  const fresh = { since: now, seen: {} }
  write(sub, fresh)
  return { user: sub, ...fresh }
}

const ensure = (sub: string) => {
  const s = store.getState()
  if (s.user === sub) return s
  const next = load(sub, Date.now())
  store.setState(next, true)
  return next
}

/**
 * Record that the person has seen `sessionId` as it stands: its last turn ended at `lastTurnAt` (null before its first).
 * Called while the session is open, again whenever that stamp moves.
 */
export function markSeen(sub: string, sessionId: string, lastTurnAt: string | null) {
  const s = ensure(sub)
  const at = lastTurnAt ?? ''
  if (Object.hasOwn(s.seen, sessionId) && s.seen[sessionId] === at) return
  const entries = Object.entries(s.seen).filter(([id]) => id !== sessionId)
  entries.push([sessionId, at])
  const seen = Object.fromEntries(entries.slice(-MAX_SESSIONS))
  write(sub, { since: s.since, seen })
  store.setState({ user: sub, since: s.since, seen }, true)
}

/**
 * This person's record, read again from storage as a list mounts (a sign-out clears it there) and kept up to date
 * (another tab's writes included).
 */
export function useSeen(sub: string): Seen {
  useEffect(() => {
    store.setState(load(sub, Date.now()), true)
    const onStorage = (e: StorageEvent) => {
      if (e.key !== key(sub)) return
      const next = parse(e.newValue)
      if (next) store.setState({ user: sub, ...next }, true)
    }
    window.addEventListener('storage', onStorage)
    return () => window.removeEventListener('storage', onStorage)
  }, [sub])
  return useStore(store, (s) => (s.user === sub ? s : NOT_READ))
}
