/**
 * What a harness turn did (its tool calls, plan, changed files, mode notices) and how long it ran, kept after the turn
 * ends.
 *
 * The server stores none of it (`oss/docs/HARNESS_SESSIONS.md`: events are not persisted), and the registry forgets
 * a direct turn as soon as history holds its reply, so without this the work log and the turn's timer would vanish
 * the moment the reply is saved. They stay for the life of the tab, keyed by the turn's saved user message: a reload
 * loses them, as it always did. Memory only, never written anywhere, and cleared with the rest of the chat state on
 * sign-out (`clearChatRegistry`): tool arguments and diffs can be sensitive.
 *
 * Pure apart from the store; a render reads a snapshot, and writes happen in an effect.
 */
import { useStore } from 'zustand'
import { createStore } from 'zustand/vanilla'
import type { CodingState } from './codingEvents'
import { tuning } from './tuning'

/** How a turn ended, for its timer row: `stoppedHere` is a Stop pressed in this tab. */
export type TurnOutcome = 'done' | 'stopped' | 'stoppedHere' | 'failed'

/** When a turn ran, as this tab saw it. */
export interface TurnClock {
  startedAt: number
  /** Unset while it runs. */
  endedAt?: number
  outcome?: TurnOutcome
  /** Picked up already running: `startedAt` is when this page subscribed, not when the turn began. */
  partial?: boolean
}

interface Memory {
  byMessage: Record<string, CodingState>
  clocks: Record<string, TurnClock>
  /** The message ids in the order they were first remembered, oldest first. */
  order: string[]
}

const empty = (): Memory => ({ byMessage: {}, clocks: {}, order: [] })
const store = createStore<Memory>(empty)

const own = <T>(record: Record<string, T>, key: string | undefined): T | undefined =>
  key !== undefined && Object.hasOwn(record, key) ? record[key] : undefined

/** `memory` with `id` remembered last and the oldest ids past the cap forgotten from every record. */
function keep(memory: Memory, id: string, change: Partial<Memory>): Memory {
  const next = { ...memory, ...change }
  const order = memory.order.includes(id) ? memory.order : [...memory.order, id]
  const kept = order.slice(-tuning.CODING_MEMORY_MAX)
  const pick = <T>(record: Record<string, T>) =>
    Object.fromEntries(
      kept.flatMap((key) => {
        const value = own(record, key)
        return value ? [[key, value] as const] : []
      }),
    )
  return { byMessage: pick(next.byMessage), clocks: pick(next.clocks), order: kept }
}

/** Remember (or update) what the turn of this user message did. The oldest turns go first past the cap. */
export function rememberCoding(userMessageId: string, coding: CodingState): void {
  store.setState((memory) =>
    keep(memory, userMessageId, { byMessage: { ...memory.byMessage, [userMessageId]: coding } }),
  )
}

/**
 * Remember when the turn of this user message ran. A clock already ended for the same start keeps its end (a later
 * render of the ended turn must not move it); a new start (Run again) replaces it.
 */
export function rememberClock(userMessageId: string, clock: TurnClock): void {
  store.setState((memory) => {
    const held = own(memory.clocks, userMessageId)
    if (
      held &&
      held.startedAt === clock.startedAt &&
      (held.endedAt !== undefined || !clock.endedAt)
    )
      return memory
    return keep(memory, userMessageId, { clocks: { ...memory.clocks, [userMessageId]: clock } })
  })
}

/** What the turn of this user message did, if this tab saw it. */
export const recallCoding = (userMessageId: string | undefined): CodingState | undefined =>
  own(store.getState().byMessage, userMessageId)

/** [`recallCoding`] for a render: re-renders when it changes. */
export const useRecalledCoding = (userMessageId: string | undefined): CodingState | undefined =>
  useStore(store, (memory) => own(memory.byMessage, userMessageId))

/** Every remembered turn's state, by its user message (a stable value until one is remembered): Code's Files panel. */
export const useRememberedCoding = (): Readonly<Record<string, CodingState>> =>
  useStore(store, (memory) => memory.byMessage)

/** Every remembered turn's clock, by its user message (a stable value until one changes): the agent map. */
export const useRememberedClocks = (): Readonly<Record<string, TurnClock>> =>
  useStore(store, (memory) => memory.clocks)

/** When the turn of this user message ran, if this tab saw it. */
export const useRecalledClock = (userMessageId: string | undefined): TurnClock | undefined =>
  useStore(store, (memory) => own(memory.clocks, userMessageId))

/** Forget everything: sign-out, or another account. */
export function clearCodingMemory(): void {
  store.setState(empty(), true)
}
