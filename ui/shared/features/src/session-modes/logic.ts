/**
 * The picker's rules, pure: which row is chosen, what the trigger says, which rows can be picked and why not.
 * The server decides all of it (ceiling, selectability, what a pick runs as); this only shapes what it said.
 *
 * The rows are the session's harness's own modes, under the harness's names. A pick always names one by id as
 * `agent:<id>`: a bare name is read by the server as a Nasiko level first (`auto` is a harness's mode at `auto`, not
 * a mode of its own that happens to be named `auto`).
 */
import { ApiError } from '@nasiko/data-access/client'
import { copy, MODE_COPY } from './copy'
import {
  SESSION_MODES,
  type HarnessMode,
  type ModeChoice,
  type SessionMode,
  type SessionModes,
} from './types'

const AGENT_PREFIX = 'agent:'

/** What a pick sends for the harness mode `id` (`PUT …/mode`, `POST /api/chat/sessions` and `POST /api/sessions`). */
export const agentKey = (id: string) => `${AGENT_PREFIX}${id}`

export const isAgentKey = (key: string) => key.startsWith(AGENT_PREFIX)

const isLevel = (value: string): value is SessionMode =>
  (SESSION_MODES as readonly string[]).includes(value)

/** The harness's modes the view lists; none on a harness without modes of its own, or from an older server. */
export const modesOf = (modes: Pick<SessionModes, 'modes'>): readonly ModeChoice[] =>
  modes.modes ?? []

/** Whether there is anything to pick: the picker draws nothing for a view with no harness modes. */
export const hasModes = (modes: Pick<SessionModes, 'modes'>) => modesOf(modes).length > 0

/**
 * The harness mode a pick names: `agent:<id>` by its id; a level name (a pick made from the CLI or over A2A) by the
 * harness's mode at that level.
 */
function modeOfKey(key: string, modes: readonly HarnessMode[]): HarnessMode | undefined {
  if (isAgentKey(key)) {
    const id = key.slice(AGENT_PREFIX.length)
    return modes.find((m) => m.id === id)
  }
  return modes.find((m) => m.level === key)
}

/**
 * The row shown as chosen: the harness mode in force (`current_mode_id`: the pick, or the harness's default, held
 * under the agent's ceiling). Null when the harness has none of its own.
 */
export function selectedKey(modes: SessionModes): string | null {
  return modes.current_mode_id ? agentKey(modes.current_mode_id) : null
}

/** The display name of a pick: the harness's name for the mode it names, else the bare id or the level's name. */
export function nameOfKey(key: string, modes: Pick<SessionModes, 'modes'>): string {
  const mode = modeOfKey(key, modesOf(modes))
  if (mode) return mode.name
  if (isAgentKey(key)) return key.slice(AGENT_PREFIX.length)
  return isLevel(key) ? MODE_COPY[key].name : key
}

/** What the trigger says: the harness's own name for the mode in force. */
export function triggerText(modes: SessionModes): string {
  const current = modesOf(modes).find((m) => m.id === modes.current_mode_id)
  return current?.name ?? MODE_COPY[modes.effective].name
}

export interface ModeRow {
  /** `agent:<id>`: what choosing the row sends. */
  key: string
  name: string
  description: string | null
  level: SessionMode
  /** The level's name, for the row's "Counts as" hint. */
  countsAs: string
  /**
   * The harness's default, the mode a session that never picked runs in; not tagged when its own name already says so
   * (a mode named "Default").
   */
  isDefault: boolean
  /** The server's reason it cannot be picked; null when it can. */
  unavailable: string | null
}

/** The harness's modes in its own order, strictest first. */
export function modeRows(modes: SessionModes): ModeRow[] {
  return modesOf(modes).map((m) => ({
    key: agentKey(m.id),
    name: m.name,
    description: m.description || null,
    level: m.level,
    countsAs: MODE_COPY[m.level].name,
    isDefault: m.default && m.name.trim().toLowerCase() !== copy.defaultTag.toLowerCase(),
    unavailable: m.selectable ? null : copy.unavailable(m.reason),
  }))
}

/**
 * The view as it will read once a pick is saved, shown while the save runs: the picked mode in force, at its own level
 * (the picker only offers rows the ceiling allows).
 */
export function withPick(modes: SessionModes, key: string): SessionModes {
  const mode = modeOfKey(key, modesOf(modes))
  if (!mode) return { ...modes, desired: key }
  return { ...modes, desired: key, current_mode_id: mode.id, effective: mode.level }
}

/**
 * What a first session on `catalog`'s harness offers before the person's harness agent for it exists (the harness
 * catalog's `modes`): the agent that session creates has approvals off and no cap (`ModeContext::for_new_agent`), so
 * every mode can be picked, and the harness's default is in force until one is.
 */
export function firstSessionModes(catalog: readonly HarnessMode[]): SessionModes {
  const current = catalog.find((m) => m.default) ?? catalog[0]
  return {
    modes: catalog.map((m) => ({ ...m, selectable: true, reason: null })),
    current_mode_id: current?.id ?? null,
    desired: null,
    effective: current?.level ?? 'ask',
    ceiling: 'auto',
    warnings: [],
  }
}

/**
 * The note beside the picker while a turn runs at a level other than the one in force (a pick made during the turn,
 * which the server reads at the next one), naming both modes as the harness does; `null` when no turn runs, its level
 * isn't known yet, or they agree.
 */
export function nextTurnNote(
  modes: SessionModes,
  runningMode: string | null | undefined,
): string | null {
  if (!runningMode || runningMode === modes.effective || !isLevel(runningMode)) return null
  return copy.nextTurn(triggerText(modes), nameOfKey(runningMode, modes))
}

/** The server's notes about the mode in force (a pick held under the cap, an unreadable stored pick), each once. */
export function warningTexts(...lists: readonly (readonly string[])[]): string[] {
  return [...new Set(lists.flat())]
}

/** A failed pick, as one sentence: the server's own reason by code, else its message, else what went wrong here. */
export function pickFailedText(error: unknown): string {
  if (error instanceof ApiError)
    return copy.pickFailed({ code: error.code, message: error.serverMessage ?? error.message })
  return copy.pickFailed({
    code: null,
    message: error instanceof Error ? error.message : 'Try again.',
  })
}
