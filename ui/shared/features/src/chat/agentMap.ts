/**
 * A coding session's agent map: every subagent its turns launched, from the same state each turn's card draws
 * (`shownCoding.ts` `turnCoding`), so the map and the inline rows always agree. Each entry is a subagent (or OpenCode's
 * call that delegates to another agent, which streams nothing of its own) with its card, the turn that launched it,
 * and what can be done about it; and each command an agent left running in the background (ACP `asyncTasks`: Claude
 * Code's background shells, Codex's background terminals), with the call that started it when the turn has it. An
 * OpenCode session's are the ports its sandbox listens on (`portEntries`): what it starts with `&` nothing reports. Pure:
 * no DOM, no fetch, no clock.
 */
import {
  codingTools,
  type CodingState,
  type CodingTask,
  type CodingTool,
  type Subagent,
} from './codingEvents'
import {
  delegationCard,
  subagentCard,
  subagentTitle,
  toolTarget,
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
  /**
   * A command left running in the background: what started it (`command`, the call's own words, when the turn has the
   * call) and the subagent that did (`parentTitle`), when one did. No detail view: nothing to stop or read here.
   */
  | (EntryBase & {
      kind: 'task'
      task: CodingTask
      /** Where it stands as its row says it: a paused one is `paused` (its card reads neither running nor ended). */
      phase: TaskPhase
      command?: string
      parentTitle?: string
    })

/** An agent of the map (a subagent, or a call that delegates to one): not a background command. */
export type AgentOnly = Exclude<AgentEntry, { kind: 'task' }>
export const isAgent = (e: AgentEntry): e is AgentOnly => e.kind !== 'task'

const ACTIVE: ReadonlySet<SubagentPhase> = new Set(['asking', 'running'])
/** Whether an entry is still at work (running, or waiting for a person's approval). */
export const atWork = (e: Pick<AgentEntry, 'card'>) => ACTIVE.has(e.card.phase)

const startOf = (at: string | undefined) => {
  const ms = at ? Date.parse(at) : NaN
  return Number.isFinite(ms) ? ms : null
}

/** Where a background command stands: a subagent's phases, and `paused`. */
export type TaskPhase = SubagentPhase | 'paused'

/**
 * Where a background command stands, as its row's icon says it: `completed` is done, `failed` failed, `stopped`
 * stopped, `paused` paused (never counted as running). Once nothing follows it any more (`live` false), one still said to
 * run or paused is `unknown`, as a subagent is; so is one `lost` (carried to a harness process that no longer runs it).
 */
export function taskPhase(task: Pick<CodingTask, 'state' | 'endedAt'>, live: boolean): TaskPhase {
  switch (task.state) {
    case 'completed':
      return 'done'
    case 'failed':
      return 'failed'
    case 'stopped':
      return 'stopped'
    case 'lost':
      return 'unknown'
    case 'running':
      return live ? 'running' : 'unknown'
    case 'paused':
      return live ? 'paused' : 'unknown'
    default:
      return task.endedAt ? 'done' : live ? 'running' : 'unknown'
  }
}

/** A background command's name: its name, else its description, else "Background command". */
export const taskTitle = (task: Pick<CodingTask, 'name' | 'description'>): string =>
  task.name?.trim() || task.description?.trim() || agentCopy.agentMap.command

/**
 * A background command's card: its name, where it stands, and how long it ran once it ended. A paused one's card reads
 * `unknown` (neither at work nor counted as running); its row says paused from the entry's own `phase`.
 */
export function taskCard(task: CodingTask, live: boolean): SubagentCard {
  const shown = taskPhase(task, live)
  const phase = shown === 'paused' ? 'unknown' : shown
  const started = startOf(task.startedAt)
  const ended = startOf(task.endedAt)
  return {
    title: taskTitle(task),
    phase,
    ms:
      phase !== 'running' && started !== null && ended !== null && ended >= started
        ? ended - started
        : undefined,
  }
}

/** The call `id` names in `coding` (the turn's or a subagent's): a saved reply's ids end in it (`<message>:<call>`). */
function callOf(coding: CodingState, id: string): CodingTool | undefined {
  const within = (s: CodingState): CodingTool | undefined => {
    if (Object.hasOwn(s.tools, id)) return s.tools[id]
    const key = s.order.find((k) => k.endsWith(`:${id}`))
    return key ? s.tools[key] : undefined
  }
  const mine = within(coding)
  if (mine) return mine
  for (const subId of coding.subagentOrder) {
    const sub = Object.hasOwn(coding.subagents, subId) ? coding.subagents[subId] : undefined
    const theirs = sub && within(sub.coding)
    if (theirs) return theirs
  }
  return undefined
}

function taskEntries(turn: MapTurn, coding: CodingState): AgentEntry[] {
  return coding.taskOrder.flatMap((id) => {
    const task = Object.hasOwn(coding.tasks, id) ? coding.tasks[id] : undefined
    if (!task) return []
    const call = task.toolCallId ? callOf(coding, task.toolCallId) : undefined
    const parent =
      task.parentId && Object.hasOwn(coding.subagents, task.parentId)
        ? coding.subagents[task.parentId]
        : undefined
    return [
      {
        kind: 'task' as const,
        key: `task:${id}`,
        task,
        phase: taskPhase(task, turn.live),
        card: taskCard(task, turn.live),
        turnKey: turn.key,
        turnText: turn.text,
        startedAt: startOf(task.startedAt),
        ...(call ? { command: toolTarget(call) } : {}),
        ...(parent ? { parentTitle: subagentTitle(parent) } : {}),
      },
    ]
  })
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
      ...taskEntries(turn, turn.coding),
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

/**
 * The ports listening in an OpenCode session's sandbox, each as a background command ("Listening on :5173"): running,
 * from no turn (`turnKey` empty), with nothing to open, stop or read. OpenCode starts what runs on (a dev server) with
 * `&`, which no adapter reports; a port is what the sandbox can tell of it.
 */
export function portEntries(ports: readonly number[]): AgentEntry[] {
  return ports.map((port) => {
    const task: CodingTask = {
      id: `port:${port}`,
      kind: 'port',
      name: agentCopy.agentMap.listeningOn(port),
      state: 'running',
    }
    return {
      kind: 'task' as const,
      key: `port:${port}`,
      task,
      phase: 'running' as const,
      card: taskCard(task, true),
      turnKey: '',
      turnText: '',
      startedAt: null,
    }
  })
}

export interface AgentCounts {
  /** The agents (subagents, and calls that delegate to one). */
  total: number
  /** The background commands; absent is none. */
  commands?: number
  /** Agents and commands at work. */
  running: number
  asking: number
}

export function agentCounts(entries: readonly AgentEntry[]): AgentCounts {
  const commands = entries.filter((e) => e.kind === 'task').length
  return {
    total: entries.length - commands,
    ...(commands ? { commands } : {}),
    running: entries.filter((e) => e.card.phase === 'running').length,
    asking: entries.filter((e) => e.card.phase === 'asking').length,
  }
}

/** "3 agents · 1 command · 2 running · 1 needs approval": what the composer's chip says. */
export function chipText(counts: AgentCounts): string {
  const t = agentCopy.agentMap
  return [
    counts.total || !counts.commands ? t.agents(counts.total) : null,
    counts.commands ? t.commands(counts.commands) : null,
    counts.running ? t.running(counts.running) : null,
    counts.asking ? t.asking(counts.asking) : null,
  ]
    .filter(Boolean)
    .join(' · ')
}

/** Whether entries come from more than one turn: then each says which. One from no turn (a port) is not counted. */
export const severalTurns = (entries: readonly AgentEntry[]) =>
  new Set(entries.filter((e) => e.turnKey).map((e) => e.turnKey)).size > 1

/** A turn's label: the start of its message, on one line. */
export function turnLabel(text: string): string {
  const line = text.replace(/\s+/g, ' ').trim()
  const max = agentTuning.AGENT_TURN_LABEL_CHARS
  return line.length > max ? `${line.slice(0, max - 1).trimEnd()}…` : line
}
