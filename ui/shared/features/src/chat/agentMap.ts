/**
 * A coding session's agent map: every subagent its turns launched, from the same state each turn's card draws
 * (`shownCoding.ts` `turnCoding`), so the map and the inline rows always agree. Each entry is a subagent (or OpenCode's
 * call that delegates to another agent, which streams nothing of its own) with its card, the turn that launched it,
 * and what can be done about it. Pure: no DOM, no fetch, no clock.
 */
import { codingTools, type CodingState, type CodingTool, type Subagent } from './codingEvents'
import {
  delegationCard,
  subagentCard,
  subagentTitle,
  type SubagentCard,
  type SubagentPhase,
} from './codingLog'
import { agentCopy } from './coding/agentCopy'
import { agentTuning } from './coding/agentTuning'

/** A turn as the map reads it. */
export interface MapTurn {
  key: string
  /** The person's message that started it: an entry's label when several turns launched agents. */
  text: string
  coding: CodingState | undefined
  /** Its subagents may still work: the turn runs, or its background phase does. */
  live: boolean
}

interface EntryBase {
  /** Unique in the map: the subagent's id, or the delegating call's. */
  key: string
  card: SubagentCard
  turnKey: string
  turnText: string
  /** When it started, for the order; null when nothing said. */
  startedAt: number | null
}

export type AgentEntry =
  /** A subagent: its own calls (`sub.coding`), and the one that started it when another subagent did. */
  | (EntryBase & { kind: 'subagent'; id: string; sub: Subagent; parentTitle?: string })
  /** A call that hands work to another agent (OpenCode's `task`): no id of its own to stop or read. */
  | (EntryBase & { kind: 'delegation'; tool: CodingTool })

const ACTIVE: ReadonlySet<SubagentPhase> = new Set(['asking', 'running'])
/** Whether an entry is still at work (running, or waiting for a person's approval). */
export const atWork = (e: Pick<AgentEntry, 'card'>) => ACTIVE.has(e.card.phase)

const startOf = (at: string | undefined) => {
  const ms = at ? Date.parse(at) : NaN
  return Number.isFinite(ms) ? ms : null
}

function subagentEntries(turn: MapTurn, coding: CodingState): AgentEntry[] {
  return coding.subagentOrder.flatMap((id) => {
    const sub = Object.hasOwn(coding.subagents, id) ? coding.subagents[id] : undefined
    if (!sub) return []
    const parent =
      sub.parentId && Object.hasOwn(coding.subagents, sub.parentId)
        ? coding.subagents[sub.parentId]
        : undefined
    return [
      {
        kind: 'subagent' as const,
        key: id,
        id,
        sub,
        card: subagentCard(sub, turn.live),
        turnKey: turn.key,
        turnText: turn.text,
        startedAt: startOf(sub.startedAt),
        ...(parent ? { parentTitle: subagentTitle(parent) } : {}),
      },
    ]
  })
}

function delegationEntries(turn: MapTurn, coding: CodingState): AgentEntry[] {
  return codingTools(coding).flatMap((tool) =>
    tool.delegation
      ? [
          {
            kind: 'delegation' as const,
            key: `call:${tool.id}`,
            tool,
            card: delegationCard(tool, turn.live),
            turnKey: turn.key,
            turnText: turn.text,
            startedAt: null,
          },
        ]
      : [],
  )
}

/**
 * Every agent the session's turns launched, once each: one a later turn reports again (a new turn adopts the subagents
 * still at work) keeps the turn that launched it and takes the later turn's word on it. At work first (waiting for an
 * approval, then running), then the rest; within each, the newest turn's first, then the latest started.
 */
export function agentEntries(turns: readonly MapTurn[]): AgentEntry[] {
  const byKey = new Map<string, { entry: AgentEntry; turn: number }>()
  turns.forEach((turn, index) => {
    if (!turn.coding) return
    for (const entry of [
      ...subagentEntries(turn, turn.coding),
      ...delegationEntries(turn, turn.coding),
    ]) {
      const known = byKey.get(entry.key)
      byKey.set(
        entry.key,
        known
          ? {
              turn: known.turn,
              entry: { ...entry, turnKey: known.entry.turnKey, turnText: known.entry.turnText },
            }
          : { entry, turn: index },
      )
    }
  })
  const rank = (e: AgentEntry) =>
    e.card.phase === 'asking' ? 0 : e.card.phase === 'running' ? 1 : 2
  return [...byKey.values()]
    .sort(
      (a, b) =>
        rank(a.entry) - rank(b.entry) ||
        b.turn - a.turn ||
        (b.entry.startedAt ?? 0) - (a.entry.startedAt ?? 0),
    )
    .map((x) => x.entry)
}

export interface AgentCounts {
  total: number
  running: number
  asking: number
}

export function agentCounts(entries: readonly AgentEntry[]): AgentCounts {
  return {
    total: entries.length,
    running: entries.filter((e) => e.card.phase === 'running').length,
    asking: entries.filter((e) => e.card.phase === 'asking').length,
  }
}

/** "3 agents · 2 running · 1 needs approval": what the composer's chip says. */
export function chipText(counts: AgentCounts): string {
  const t = agentCopy.agentMap
  return [
    t.agents(counts.total),
    counts.running ? t.running(counts.running) : null,
    counts.asking ? t.asking(counts.asking) : null,
  ]
    .filter(Boolean)
    .join(' · ')
}

/** Whether entries come from more than one turn: then each says which. */
export const severalTurns = (entries: readonly AgentEntry[]) =>
  new Set(entries.map((e) => e.turnKey)).size > 1

/** A turn's label: the start of its message, on one line. */
export function turnLabel(text: string): string {
  const line = text.replace(/\s+/g, ' ').trim()
  const max = agentTuning.AGENT_TURN_LABEL_CHARS
  return line.length > max ? `${line.slice(0, max - 1).trimEnd()}…` : line
}
