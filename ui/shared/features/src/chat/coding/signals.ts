/**
 * What Code's session list and rail need from Chat to say a session's status: its pending approvals (the same
 * `GET /api/hitl/pending` poll and request index Waiting reads, `pending.ts` `pendingBySession`) and whether this tab is
 * running a turn there (the user's turn registry). A poll from an older sign-in is ignored, as Waiting ignores it.
 */
import { useMemo, useSyncExternalStore } from 'react'
import { useStore } from 'zustand'
import { signInGeneration } from '@nasiko/app-core/session'
import { usePendingRequests } from '../api'
import { hitlIndexStore, pendingBySession, selectHitlIndex } from '../pending'
import { useChatRegistry } from '../registry'
import { isLivePhase } from '../turnMachine'

export interface CodingSignals {
  /** Pending approvals per session id. */
  approvals: ReadonlyMap<string, number>
  /** Sessions this tab is running a turn on now. */
  live: ReadonlySet<string>
}

const NO_APPROVALS: ReadonlyMap<string, number> = new Map()

/** Another tab's sign-in changes the generation in storage; read it as a subscribed value, never mid-render. */
const onStorage = (l: () => void) => {
  window.addEventListener('storage', l)
  return () => window.removeEventListener('storage', l)
}

/** `sessionIds`: the caller's own coding sessions as listed; only their approvals count. */
export function useCodingSignals(userId: string, sessionIds: readonly string[]): CodingSignals {
  const pending = usePendingRequests(userId)
  const index = useStore(hitlIndexStore, selectHitlIndex(userId))
  const generation = useSyncExternalStore(onStorage, signInGeneration)
  const items =
    pending.data && pending.data.generation === generation ? pending.data.items : undefined
  const registry = useChatRegistry(userId)
  const turns = useStore(registry.store, (s) => s.list)
  const key = sessionIds.join('\n')
  const approvals = useMemo(
    () => (items ? pendingBySession(items, new Set(key.split('\n')), index) : NO_APPROVALS),
    [items, key, index],
  )
  const live = useMemo(
    () => new Set(turns.filter((t) => t.coding && isLivePhase(t.phase)).map((t) => t.sessionId)),
    [turns],
  )
  return { approvals, live }
}
