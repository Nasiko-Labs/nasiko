/**
 * The picker's rules, pure: which row is chosen, what the trigger says, which rows can be picked and why not.
 * The server decides all of it (ceiling, selectability, what a pick runs as); this only shapes what it said.
 */
import { ApiError } from '@nasiko/data-access/client'
import { copy, MODE_COPY } from './copy'
import { SESSION_MODES, type SessionMode, type SessionModes } from './types'

const AGENT_PREFIX = 'agent:'

/** What `PUT …/mode` takes for one of the agent's own modes. */
export const agentKey = (id: string) => `${AGENT_PREFIX}${id}`

export const isAgentKey = (key: string) => key.startsWith(AGENT_PREFIX)

/**
 * The row shown as chosen: the agent mode the user picked, else the mode Nasiko holds the session to. That is the pick
 * held under the agent's ceiling, or the session's legacy level while nothing was picked: always what is in force.
 */
export function selectedKey(modes: SessionModes): string {
  return modes.desired !== null && isAgentKey(modes.desired) ? modes.desired : modes.effective
}

/** The display name of a pick (`plan`…`auto`, or `agent:<id>`: the agent's own name for it, else the bare id). */
export function nameOfKey(key: string, modes: Pick<SessionModes, 'agent_modes'>): string {
  if (!isAgentKey(key)) return MODE_COPY[key as SessionMode]?.name ?? key
  const id = key.slice(AGENT_PREFIX.length)
  return modes.agent_modes.find((m) => m.id === id)?.name ?? id
}

/** What the trigger says: the chosen mode's name, and `default` while the user never picked one. */
export function triggerText(modes: SessionModes): string {
  const name = nameOfKey(selectedKey(modes), modes)
  return modes.desired === null ? `${name} (${copy.defaultSuffix})` : name
}

export interface CanonicalRow {
  mode: SessionMode
  name: string
  summary: string
  /** The server's reason it cannot be picked; null when it can. */
  unavailable: string | null
  /** The mode Nasiko holds the session to before anything was picked. */
  isDefault: boolean
}

/** The four modes in order, from the least an agent may do on its own to the most. */
export function canonicalRows(modes: SessionModes): CanonicalRow[] {
  return SESSION_MODES.flatMap((mode) => {
    const choice = modes.canonical.find((c) => c.mode === mode)
    if (!choice) return []
    return [
      {
        mode,
        name: MODE_COPY[mode].name,
        summary: MODE_COPY[mode].summary,
        unavailable: choice.enabled ? null : copy.unavailable(choice.reason),
        isDefault: modes.desired === null && modes.effective === mode,
      },
    ]
  })
}

export interface AgentRow {
  key: string
  name: string
  description: string | null
  /** The Nasiko mode the agent's mode is held to, by name. */
  countsAs: string
  unavailable: string | null
}

/** The agent's own modes as it last advertised them, in its own order. */
export function agentRows(modes: SessionModes): AgentRow[] {
  return modes.agent_modes.map((m) => ({
    key: agentKey(m.id),
    name: m.name,
    description: m.description ?? null,
    countsAs: MODE_COPY[m.counts_as].name,
    unavailable: m.selectable ? null : copy.unavailable(m.reason),
  }))
}

/**
 * The view as it will read once a pick is saved, shown while the save runs. A canonical pick runs as itself (the
 * picker only offers rows under the ceiling); an agent mode runs as the Nasiko mode it counts as.
 */
export function withPick(modes: SessionModes, key: string): SessionModes {
  const agent = modes.agent_modes.find((m) => agentKey(m.id) === key)
  const effective = isAgentKey(key) ? (agent?.counts_as ?? modes.effective) : (key as SessionMode)
  return { ...modes, desired: key, effective, managed: true }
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
