/**
 * What a harness turn did (its tool calls, plan, changed files, mode notices), kept after the turn ends.
 *
 * The server stores none of it (`oss/docs/HARNESS_SESSIONS.md`: events are not persisted), and the registry forgets
 * a direct turn as soon as history holds its reply, so without this the tool list, the changed files and the
 * turn-end summary would vanish the moment the reply is saved. They stay for the life of the tab, keyed by the turn's
 * saved user message: a reload loses them, as it always did. Memory only, never written anywhere, and cleared with the
 * rest of the chat state on sign-out (`clearChatRegistry`): tool arguments and diffs can be sensitive.
 *
 * Pure apart from the store; a render reads a snapshot, and writes happen in an effect.
 */
import { useStore } from 'zustand'
import { createStore } from 'zustand/vanilla'
import type { CodingState } from './codingEvents'
import { tuning } from './tuning'

interface Memory {
  byMessage: Record<string, CodingState>
  /** The message ids in the order they were first remembered, oldest first. */
  order: string[]
}

const empty = (): Memory => ({ byMessage: {}, order: [] })
const store = createStore<Memory>(empty)

const recalled = (memory: Memory, userMessageId: string | undefined): CodingState | undefined =>
  userMessageId !== undefined && Object.hasOwn(memory.byMessage, userMessageId)
    ? memory.byMessage[userMessageId]
    : undefined

/** Remember (or update) what the turn of this user message did. The oldest turns go first past the cap. */
export function rememberCoding(userMessageId: string, coding: CodingState): void {
  store.setState((memory) => {
    const known = Object.hasOwn(memory.byMessage, userMessageId)
    const order = known ? memory.order : [...memory.order, userMessageId]
    const kept = order.slice(-tuning.CODING_MEMORY_MAX)
    const byMessage = Object.fromEntries(
      kept.flatMap((id) => {
        const value = id === userMessageId ? coding : memory.byMessage[id]
        return value ? [[id, value] as const] : []
      }),
    )
    return { byMessage, order: kept }
  })
}

/** What the turn of this user message did, if this tab saw it. */
export const recallCoding = (userMessageId: string | undefined): CodingState | undefined =>
  recalled(store.getState(), userMessageId)

/** [`recallCoding`] for a render: re-renders when it changes. */
export const useRecalledCoding = (userMessageId: string | undefined): CodingState | undefined =>
  useStore(store, (memory) => recalled(memory, userMessageId))

/** Forget everything: sign-out, or another account. */
export function clearCodingMemory(): void {
  store.setState(empty(), true)
}
