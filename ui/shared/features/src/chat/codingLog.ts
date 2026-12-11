/**
 * A harness turn, in the order it happened, the one layout every mode uses (TurnView folds it under the turn's timer
 * row and shows the turn's answer below it): the agent's messages between its calls, each call as a row that says what
 * it did ("Ran npm test", "Read src/date.ts"), consecutive calls grouped under one sentence ("Read 3 files, ran 2
 * commands") with the thinking between them, the plan card, the mode's notices and a pending approval each in their
 * place, breaking a group. A subagent the turn started is a row where it was first seen (also breaking a group),
 * opening onto its own work laid out the same way, its own subagents nested in it; a call that delegates to another
 * agent (OpenCode's `task`) is drawn as such a row too, without a transcript. Also what a running turn's live activity
 * row says, the turn timer's words, and a coding session's saved reply, calls and subagents, read back as the same rows
 * after a reload.
 *
 * The grouping follows T3 Code's work log (MIT, Copyright (c) 2026 T3 Tools Inc.; `MessagesTimeline.logic.ts`),
 * rebuilt on this app's coding events.
 *
 * Pure: no DOM, no clock.
 */
import {
  codingNow,
  emptyCoding,
  laterTask,
  type ArgsView,
  type CodingLogItem,
  type CodingNotice,
  type CodingState,
  type CodingTask,
  type CodingTool,
  type Subagent,
} from './codingEvents'
import type { TurnOutcome } from './codingMemory'
import { copy } from './copy'
import { codingAgentOf, isObject } from './recorded'
import { tuning } from './tuning'
import type { ChatMessage } from './types'

const TOOL_KINDS = [
  'read',
  'edit',
  'delete',
  'move',
  'execute',
  'search',
  'fetch',
  'think',
  'skill',
  'other',
] as const
/**
 * What a call does, as the log names and draws it; an MCP tool and a kind this build doesn't know are `other`. `skill`
 * is a skill load, which the server names by its skill (`coding/events.rs` `skill_of`).
 */
export type ToolKind = (typeof TOOL_KINDS)[number]

export function toolKind(tool: Pick<CodingTool, 'kind' | 'mcp'>): ToolKind {
  if (tool.mcp) return 'other'
  const kind = tool.kind ?? ''
  return (TOOL_KINDS as readonly string[]).includes(kind) ? (kind as ToolKind) : 'other'
}

/** Where a call stands, as its row's verb says it. `unknown` is a status this build doesn't know. */
export type ToolPhase = 'going' | 'asking' | 'done' | 'failed' | 'declined' | 'stopped' | 'unknown'

const PHASES: Record<string, ToolPhase> = {
  pending: 'going',
  approved: 'going',
  in_progress: 'going',
  awaiting_approval: 'asking',
  completed: 'done',
  failed: 'failed',
  rejected: 'declined',
  canceled: 'stopped',
  expired: 'stopped',
}

/** A call with no status yet has only just started. */
export const toolPhase = (status: string | undefined): ToolPhase =>
  status === undefined ? 'going' : Object.hasOwn(PHASES, status) ? PHASES[status] : 'unknown'

const WORKSPACE =
  /^\/workspace(?:\/s-[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12})?(?=\/|$)/i

/**
 * `path` relative to the session's workspace: `/workspace/` and a session folder (`/workspace/s-<uuid>/`, a harness
 * agent's) dropped, the workspace itself `.`. A path elsewhere is left as it is.
 */
export function inWorkspace(path: string): string {
  const root = WORKSPACE.exec(path)
  if (!root) return path
  return path.slice(root[0].length).replace(/^\/+/, '') || '.'
}

/** A workspace path inside a title or a command: after the start, a space, a quote, a bracket or `=`. */
const PATH_IN_TEXT = /(^|[\s"'`(=:,;])(\/workspace(?=[/\s"'`),;]|$)[^\s"'`),;]*)/g

/** Every workspace path in `text` made relative, as `inWorkspace` does for one. */
export const relativize = (text: string): string =>
  text.replace(PATH_IN_TEXT, (_, lead: string, path: string) => `${lead}${inWorkspace(path)}`)

/** The words a title may open with that say what its kind already says: "Read src/a.ts" is read `src/a.ts`. */
const TITLE_VERBS: Record<ToolKind, readonly string[]> = {
  read: ['read', 'view', 'open', 'cat'],
  edit: ['edit', 'write', 'create', 'update', 'patch', 'apply'],
  delete: ['delete', 'remove'],
  move: ['move', 'rename'],
  execute: ['run', 'execute', 'exec'],
  search: ['search', 'grep', 'find'],
  fetch: ['fetch', 'get', 'download'],
  think: ['think'],
  skill: ['load'],
  other: ['call'],
}

function withoutVerb(title: string, kind: ToolKind): string {
  const [first = '', ...rest] = title.split(/\s+/)
  const word = first.toLowerCase().replace(/:$/, '')
  return rest.length && TITLE_VERBS[kind].includes(word) ? rest.join(' ') : title
}

const firstLine = (text: string) => text.split('\n')[0]?.trim() ?? ''

function pathsText(paths: readonly string[], total: number): string {
  const [first] = paths
  if (first === undefined) return ''
  const more = Math.max(total, paths.length) - 1
  return more > 0 ? copy.coding.andMore(inWorkspace(first), more) : inWorkspace(first)
}

/** What a call works on, relative to the workspace: the command, the file, the search, the address or its title. */
export function toolTarget(tool: CodingTool): string {
  const kind = toolKind(tool)
  const args = tool.args
  const target = (() => {
    switch (args?.view) {
      case 'command':
        return relativize(firstLine(args.cmd))
      case 'fetch':
        return args.url
      case 'paths':
        return args.op === 'search' && args.query
          ? copy.coding.searchFor(args.query)
          : pathsText(
              args.paths.map((p) => p.path),
              args.count,
            )
      case 'diff':
        return pathsText(
          args.files.map((f) => f.path),
          args.files.length,
        )
    }
    const locations = tool.locations ?? []
    if (locations.length)
      return pathsText(
        locations.map((l) => l.path),
        locations.length,
      )
    const title = tool.title?.trim() || tool.name?.trim()
    return title ? withoutVerb(relativize(title), kind) : ''
  })()
  return target || copy.coding.someTarget[kind]
}

/** A call's row, in words: "Ran npm test", "Reading src/date.ts", "Declined rm -rf build". */
export function toolLabel(tool: CodingTool): string {
  const kind = toolKind(tool)
  const phase = toolPhase(tool.status)
  const words = copy.coding.verb[kind]
  const verb =
    phase === 'going' || phase === 'asking'
      ? words.going
      : phase === 'unknown'
        ? words.done
        : words[phase]
  const target = toolTarget(tool)
  return target ? `${verb} ${target}` : verb
}

/** "Read 3 files, ran 2 commands, edited 1 file": a group's calls counted by kind, in the order each kind came. */
export function groupSentence(tools: readonly CodingTool[]): string {
  const sentence = [...countKinds(tools)]
    .map(([kind, n]) => copy.coding.groupPart[kind](n))
    .join(', ')
  return sentence.charAt(0).toUpperCase() + sentence.slice(1)
}

function countKinds(tools: readonly CodingTool[]): Map<ToolKind, number> {
  const counts = new Map<ToolKind, number>()
  for (const tool of tools) {
    const kind = toolKind(tool)
    counts.set(kind, (counts.get(kind) ?? 0) + 1)
  }
  return counts
}

/** The kind most of a group's calls are (the first to come on a tie): its icon. */
export function mainKind(tools: readonly CodingTool[]): ToolKind {
  let best: [ToolKind, number] = ['other', 0]
  for (const entry of countKinds(tools)) if (entry[1] > best[1]) best = entry
  return best[0]
}

/** A step inside a group of calls: a call, or what the agent thought between two of them. */
export type GroupStep =
  { kind: 'tool'; key: string; tool: CodingTool } | { kind: 'thought'; key: string; text: string }

export type LogEntry =
  | { kind: 'text'; key: string; text: string }
  | { kind: 'thought'; key: string; text: string }
  | { kind: 'plan'; key: string }
  | { kind: 'notice'; key: string; notice: CodingNotice }
  | { kind: 'approval'; key: string; tool: CodingTool }
  | { kind: 'tool'; key: string; tool: CodingTool }
  | { kind: 'group'; key: string; steps: GroupStep[] }
  /** A subagent the turn (or a subagent) started, by its id in the turn's `subagents`. */
  | { kind: 'subagent'; key: string; id: string }
  /** A call that hands work to another agent, drawn as a subagent's card. */
  | { kind: 'delegation'; key: string; tool: CodingTool }

/** A turn as it is shown: what it did, in order, and the answer it ended on. */
export interface TurnLog {
  entries: LogEntry[]
  /**
   * The text the turn ended on (the agent's last message, after its last call), shown as the reply below the log; `null`
   * when the turn has ended, or so far stands, on something else.
   */
  answer: string | null
  /**
   * Whether the reply's text is in the log, between the calls. False for a reply saved before the server kept where its
   * calls came: that reply is shown whole, after its calls.
   */
  placed: boolean
}

/** The subagents some log names (the turn's own, or a subagent's). */
function subagentsLogged(s: CodingState): Set<string> {
  const logs = [s.log, ...Object.values(s.subagents).map((sub) => sub.coding.log)]
  return new Set(logs.flatMap((log) => log.flatMap((i) => (i.kind === 'subagent' ? [i.id] : []))))
}

/**
 * The turn in order: each piece of the reply as its own entry; consecutive calls and the thinking between them as one
 * group when there are two calls or more, else as their own rows; the plan card where the first plan came; each mode
 * notice where it happened; each subagent started, and each call that delegates to another agent, where it came; and
 * each call a person is being asked about (`asking`, by call id) alone in its place. A piece of text the turn ends on
 * is its answer, not an entry. A call or subagent the log has no place for (it was full) goes after everything else,
 * and a plan it has no place for goes first.
 *
 * `whose` is `subagent` for a subagent's own log: only the turn's own text can be its answer, so every piece stays an
 * entry, and the turn's own log places the subagents no log has room for.
 */
export function turnLog(
  s: CodingState,
  asking: ReadonlySet<string> = new Set(),
  whose: 'turn' | 'subagent' = 'turn',
): TurnLog {
  const items = s.log
  const last = items.at(-1)
  const answer = whose === 'turn' && last?.kind === 'text' ? last.text.trim() : null
  const inLog = new Set(items.flatMap((item) => (item.kind === 'tool' ? [item.id] : [])))
  const unplaced = s.order
    .filter((id) => !inLog.has(id))
    .map((id) => ({ kind: 'tool' as const, id }))
  const logged = whose === 'turn' ? subagentsLogged(s) : null
  const homeless = logged
    ? s.subagentOrder
        .filter((id) => !logged.has(id))
        .map((id) => ({ kind: 'subagent' as const, id }))
    : []
  const planless = s.plan !== null && !items.some((item) => item.kind === 'plan')
  const body: CodingLogItem[] = [
    ...(planless ? [{ kind: 'plan' as const }] : []),
    ...(answer === null ? items : items.slice(0, -1)),
    ...unplaced,
    ...homeless,
  ]
  const entries: LogEntry[] = []
  let run: GroupStep[] = []
  const flush = () => {
    const tools = run.filter((step) => step.kind === 'tool')
    const [first] = tools
    if (first && tools.length > 1)
      entries.push({ kind: 'group', key: `group-${first.tool.id}`, steps: run })
    else
      for (const step of run)
        entries.push(
          step.kind === 'tool'
            ? { kind: 'tool', key: step.key, tool: step.tool }
            : { kind: 'thought', key: step.key, text: step.text },
        )
    run = []
  }
  body.forEach((item: CodingLogItem, i) => {
    switch (item.kind) {
      case 'thought':
        if (item.text.trim()) run.push({ kind: 'thought', key: `thought-${i}`, text: item.text })
        return
      case 'tool': {
        const tool = Object.hasOwn(s.tools, item.id) ? s.tools[item.id] : undefined
        if (!tool) return
        // A skill load stands on its own line, never folded into a group's sentence.
        const own = toolKind(tool) === 'skill'
        if (!asking.has(tool.id) && !tool.delegation && !own) {
          run.push({ kind: 'tool', key: tool.id, tool })
          return
        }
        flush()
        if (own && !asking.has(tool.id)) {
          entries.push({ kind: 'tool', key: tool.id, tool })
          return
        }
        entries.push(
          asking.has(tool.id)
            ? { kind: 'approval', key: `approval-${tool.id}`, tool }
            : { kind: 'delegation', key: `delegation-${tool.id}`, tool },
        )
        return
      }
      case 'subagent':
        flush()
        entries.push({ kind: 'subagent', key: `subagent-${item.id}`, id: item.id })
        return
      case 'text':
        flush()
        if (item.text.trim())
          entries.push({ kind: 'text', key: `text-${i}`, text: item.text.trim() })
        return
      case 'plan':
        flush()
        if (s.plan?.length) entries.push({ kind: 'plan', key: 'plan' })
        return
      case 'notice':
        flush()
        entries.push({ kind: 'notice', key: `notice-${i}`, notice: item.notice })
        return
    }
  })
  flush()
  return { entries, answer, placed: items.some((item) => item.kind === 'text') }
}

/** The calls of a group, in order. */
export const groupTools = (steps: readonly GroupStep[]): CodingTool[] =>
  steps.flatMap((step) => (step.kind === 'tool' ? [step.tool] : []))

/** An approval's outcome as the call's status, from the stream's approval or the request's own row. */
const ANSWERED: Record<string, string> = {
  approved: 'approved',
  resolved: 'approved',
  rejected: 'rejected',
  expired: 'expired',
  canceled: 'canceled',
}

/**
 * `s` with each call still waiting for an answer that has one given the answer's outcome, so a row reads "Declined npm"
 * even before the stream says so. `answered` is each request's status (`hitl_requests`) by its id.
 */
export function withAnswers(
  s: CodingState,
  answered: Readonly<Record<string, string>>,
): CodingState {
  let next = s
  for (const approval of Object.values(s.approvals)) {
    const said = Object.hasOwn(answered, approval.hitlId)
      ? answered[approval.hitlId]
      : approval.status
    const status = said && Object.hasOwn(ANSWERED, said) ? ANSWERED[said] : undefined
    if (status) next = answeredCall(next, approval.toolId, status)
  }
  return next
}

/** `s` with the call `id` (the turn's own or a subagent's) given `status`, if it still waits for an answer. */
function answeredCall(s: CodingState, id: string, status: string): CodingState {
  const tool = Object.hasOwn(s.tools, id) ? s.tools[id] : undefined
  if (tool) {
    if (tool.status !== 'awaiting_approval') return s
    return { ...s, tools: { ...s.tools, [id]: { ...tool, status } } }
  }
  for (const subId of s.subagentOrder) {
    const sub = Object.hasOwn(s.subagents, subId) ? s.subagents[subId] : undefined
    if (!sub || !Object.hasOwn(sub.coding.tools, id)) continue
    const coding = answeredCall(sub.coding, id, status)
    return coding === sub.coding
      ? s
      : { ...s, subagents: { ...s.subagents, [subId]: { ...sub, coding } } }
  }
  return s
}

/** `coding_agent.tool_calls[].status` (`types/src/coding_agent.rs`) as a live call's status. */
const SAVED_STATUSES: Record<string, string> = {
  succeeded: 'completed',
  failed: 'failed',
  timed_out: 'failed',
  denied: 'rejected',
  cancelled: 'canceled',
}

/** Where a call came in its saved reply (`metadata.coding_agent.reply_offsets`, a string index by call id), if said. */
function offsetOf(offsets: unknown, callId: unknown): number | undefined {
  if (!isObject(offsets) || typeof callId !== 'string' || !Object.hasOwn(offsets, callId))
    return undefined
  const at = offsets[callId]
  return typeof at === 'number' && Number.isInteger(at) && at >= 0 ? at : undefined
}

/** A saved call (`coding_agent.tool_calls[]`) as a live one, under `id`; `null` for one without a name. */
function savedTool(call: unknown, id: string): CodingTool | null {
  if (!isObject(call) || typeof call.name !== 'string' || !call.name.trim()) return null
  const status = typeof call.status === 'string' ? call.status : ''
  return {
    id,
    kind: typeof call.kind === 'string' ? call.kind : undefined,
    title: call.name,
    status: Object.hasOwn(SAVED_STATUSES, status) ? SAVED_STATUSES[status] : 'unknown',
  }
}

/** A saved call's own id, else its index: what its key ends with. */
const callKey = (call: unknown, i: number) =>
  isObject(call) && typeof call.id === 'string' && call.id ? call.id : String(i)

const savedText = (v: unknown) => (typeof v === 'string' && v.trim() ? v : undefined)
const savedTime = (v: unknown) => {
  const ms = typeof v === 'string' ? Date.parse(v) : NaN
  return Number.isFinite(ms) ? ms : undefined
}

/**
 * A subagent as a reply row keeps it (`coding_agent.subagents[]`: its facts, its first calls, metadata only, and its
 * call count), with its calls as its log; `null` for one without an id.
 */
function savedSubagent(raw: unknown, messageId: string): Subagent | null {
  if (!isObject(raw) || typeof raw.id !== 'string' || !raw.id) return null
  const tools: Record<string, CodingTool> = {}
  const order: string[] = []
  const calls: unknown[] = Array.isArray(raw.tool_calls) ? raw.tool_calls : []
  calls.forEach((call, i) => {
    const tool = savedTool(call, `${messageId}:${String(raw.id)}:${callKey(call, i)}`)
    if (!tool || Object.hasOwn(tools, tool.id) || order.length >= tuning.MAX_CODING_TOOLS) return
    tools[tool.id] = tool
    order.push(tool.id)
  })
  const model = isObject(raw.model) ? raw.model : null
  const modelId = savedText(model?.id)
  const modelName = savedText(model?.name)
  const count = typeof raw.tool_call_count === 'number' ? raw.tool_call_count : order.length
  return {
    id: raw.id,
    parentId: typeof raw.parent_id === 'string' && raw.parent_id ? raw.parent_id : null,
    parentToolId: savedText(raw.parent_tool_id),
    title: savedText(raw.title),
    role: savedText(raw.role),
    state: savedText(raw.state),
    stopReason: savedText(raw.stop_reason),
    model: modelId || modelName ? { id: modelId, name: modelName } : undefined,
    startedAt: savedText(raw.started_at),
    endedAt: savedText(raw.ended_at),
    toolCalls: count,
    prompt: savedText(raw.prompt),
    report: savedText(raw.report),
    coding: { ...emptyCoding(), tools, order, log: order.map((id) => ({ kind: 'tool', id })) },
  }
}

/**
 * A background command as a reply keeps it (`coding_agent.tasks[]`, the `task` event's fields); `null` for one without
 * an id, or Claude Code's own unprompted cycle (`turn`).
 */
export function savedTask(raw: unknown): CodingTask | null {
  if (!isObject(raw) || typeof raw.id !== 'string' || !raw.id || raw.kind === 'turn') return null
  return {
    id: raw.id,
    kind: savedText(raw.kind),
    name: savedText(raw.name),
    description: savedText(raw.description),
    state: savedText(raw.state),
    toolCallId: savedText(raw.tool_call_id),
    parentId: typeof raw.parent_id === 'string' && raw.parent_id ? raw.parent_id : null,
    startedAt: savedText(raw.started_at),
    endedAt: savedText(raw.ended_at),
  }
}

/** Something the reply is cut at: a call or a subagent the turn's own session started, at its place in the text. */
interface Placed {
  at: number
  /** When it started, to order a call and a subagent at the same place. */
  started?: number
  item: CodingLogItem
}

/**
 * The calls and subagents a coding session's replies were saved with (`metadata.coding_agent.tool_calls`: metadata
 * only, a title, a kind and a status each; `metadata.coding_agent.subagents`, present only when the turn had some), as a
 * turn's, so a reload shows the same rows; `null` when there are none. A call with no result recorded reads as done.
 * Where the server kept each call's place in the reply (`metadata.coding_agent.reply_offsets`, and a subagent's
 * `reply_offset`, UTF-16 indexes, as a JS string's are), the reply is cut there, so its text, its calls and its
 * subagents come back in order; a call with no place of its own goes where the one before it went, a subagent with none
 * after the last call, and at one place a subagent goes before a call that started after it. A subagent started by
 * another goes in that one's log, after its calls (its log keeps no text, so nothing says where). The background commands
 * a reply keeps (`metadata.coding_agent.tasks`) come back too, a later reply's word on one laid over an earlier's.
 */
export function savedCoding(replies: readonly ChatMessage[]): CodingState | null {
  const tools: Record<string, CodingTool> = {}
  const order: string[] = []
  const log: CodingLogItem[] = []
  const subagents: Record<string, Subagent> = {}
  const subagentOrder: string[] = []
  const tasks: Record<string, CodingTask> = {}
  const taskOrder: string[] = []
  for (const m of replies) {
    if (m.role !== 'assistant') continue
    const coding = codingAgentOf(m.metadata)
    const kept: unknown[] = Array.isArray(coding?.tasks) ? coding.tasks : []
    for (const raw of kept) {
      const task = savedTask(raw)
      if (!task) continue
      const known = Object.hasOwn(tasks, task.id) ? tasks[task.id] : undefined
      if (!known && taskOrder.length >= tuning.MAX_CODING_TASKS) continue
      tasks[task.id] = laterTask(known, task)
      if (!known) taskOrder.push(task.id)
    }
    const calls: unknown[] = Array.isArray(coding?.tool_calls) ? coding.tool_calls : []
    const subs: unknown[] = Array.isArray(coding?.subagents) ? coding.subagents : []
    if (!calls.length && !subs.length) continue
    const offsets = isObject(coding?.reply_offsets) ? coding.reply_offsets : null
    const content = typeof m.content === 'string' ? m.content : ''
    const placed: Placed[] = []
    let at = 0
    calls.forEach((call, i) => {
      if (order.length >= tuning.MAX_CODING_TOOLS) return
      const tool = savedTool(call, `${m.id}:${callKey(call, i)}`)
      if (!tool || Object.hasOwn(tools, tool.id)) return
      tools[tool.id] = tool
      order.push(tool.id)
      at = Math.min(offsetOf(offsets, isObject(call) ? call.id : undefined) ?? at, content.length)
      placed.push({
        at,
        started: isObject(call) ? savedTime(call.started_at) : undefined,
        item: { kind: 'tool', id: tool.id },
      })
    })
    const afterCalls = at
    let cut = !!offsets
    // A subagent goes after the ones before it, at its place among the calls.
    let floor = 0
    for (const raw of subs) {
      const sub = savedSubagent(raw, m.id)
      if (!sub || Object.hasOwn(subagents, sub.id)) continue
      if (subagentOrder.length >= tuning.MAX_SUBAGENTS) break
      subagents[sub.id] = sub
      subagentOrder.push(sub.id)
      const parent =
        sub.parentId && sub.parentId !== sub.id && Object.hasOwn(subagents, sub.parentId)
          ? subagents[sub.parentId]
          : undefined
      if (parent) {
        const nested = [...parent.coding.log, { kind: 'subagent' as const, id: sub.id }]
        subagents[parent.id] = { ...parent, coding: { ...parent.coding, log: nested } }
        continue
      }
      const offset = isObject(raw) ? offsetOf({ at: raw.reply_offset }, 'at') : undefined
      if (offset !== undefined) cut = true
      const where: Placed = {
        at: Math.min(offset ?? afterCalls, content.length),
        started: savedTime(sub.startedAt),
        item: { kind: 'subagent', id: sub.id },
      }
      const later = (p: Placed) =>
        p.at > where.at ||
        (p.at === where.at &&
          p.started !== undefined &&
          where.started !== undefined &&
          p.started > where.started)
      const i = placed.findIndex((p, j) => j >= floor && later(p))
      const index = i < 0 ? placed.length : i
      placed.splice(index, 0, where)
      floor = index + 1
    }
    let from = 0
    const text = (to: number) => {
      if (cut && to > from) log.push({ kind: 'text', text: content.slice(from, to) })
      from = Math.max(from, to)
    }
    for (const p of placed) {
      text(p.at)
      log.push(p.item)
    }
    text(content.length)
  }
  return order.length || subagentOrder.length || taskOrder.length
    ? { ...emptyCoding(), tools, order, log, subagents, subagentOrder, tasks, taskOrder }
    : null
}

/** What a running turn's activity row says it does now. */
export type ActivityNow =
  | { kind: 'asking' }
  | { kind: 'thinking' }
  | { kind: 'tool'; tool: CodingTool }
  | { kind: 'working' }
  /** One of its subagents acted last and still runs: what that one does now (`thoughts` its thinking). */
  | { kind: 'subagent'; title: string; now: ActivityNow; thoughts: string }

/**
 * A person's approval first, then the agent's last act: thinking, the newest call still going, or a subagent that still
 * runs (what that one does); else working.
 */
export function liveActivity(s: CodingState, asking: boolean): ActivityNow {
  const now = codingNow(s)
  if (asking || now?.kind === 'asking') return { kind: 'asking' }
  if (now?.kind === 'thinking') return { kind: 'thinking' }
  if (now?.kind === 'tool') return { kind: 'tool', tool: now.tool }
  const id = s.latest === 'subagent' ? s.latestSubagent : null
  const sub = id && Object.hasOwn(s.subagents, id) ? s.subagents[id] : undefined
  if (sub && subagentPhase(sub, true) === 'running')
    return {
      kind: 'subagent',
      title: subagentTitle(sub),
      now: liveActivity(sub.coding, false),
      thoughts: sub.coding.thoughts,
    }
  return { kind: 'working' }
}

/** Where a subagent stands, as its row's icon says it. `unknown` is one still said to run once the turn is over. */
export type SubagentPhase = 'running' | 'asking' | 'done' | 'failed' | 'stopped' | 'unknown'

/** Why an idle subagent stopped, as a phase: an error failed, a cancel stopped it, anything else is done. */
const stoppedAs = (reason: string | undefined): SubagentPhase =>
  reason === 'error'
    ? 'failed'
    : reason === 'cancelled' || reason === 'canceled'
      ? 'stopped'
      : 'done'

/**
 * A subagent's phase from ACP's work state (`running`, `requires_action`, `idle` with its stop reason; any other state
 * is read from its stop reason and end, else as running). Once the turn is over (`turnRunning` false) nothing of it
 * runs, whatever it was last said to do.
 */
export function subagentPhase(
  sub: Pick<Subagent, 'state' | 'stopReason' | 'endedAt'>,
  turnRunning: boolean,
): SubagentPhase {
  const going = (phase: SubagentPhase) => (turnRunning ? phase : 'unknown')
  if (sub.state === 'running') return going('running')
  if (sub.state === 'requires_action') return going('asking')
  if (sub.state === 'idle' || sub.stopReason) return stoppedAs(sub.stopReason)
  return sub.endedAt ? 'done' : going('running')
}

/** A subagent's name: its title, else its role, else "Subagent". */
export const subagentTitle = (sub: Pick<Subagent, 'title' | 'role'>): string =>
  sub.title?.trim() || sub.role?.trim() || copy.coding.subagent

/** What a subagent's row shows of it, live or saved, or of a call that delegates to another agent. */
export interface SubagentCard {
  title: string
  /** Its type (Claude Code's `Explore`, OpenCode's `explore`), unless it is the title. */
  role?: string
  model?: string
  phase: SubagentPhase
  /** How long it ran, once it went idle. */
  ms?: number
  toolCount?: number
  prompt?: string
  report?: string
  error?: string
}

/** "claude-test · 1m 2s · 3 tool calls": what is known of a subagent's card, in that order (its row and the agent map). */
export function cardFacts(card: SubagentCard): string {
  return [
    card.model,
    card.ms !== undefined ? copy.coding.clock(card.ms) : undefined,
    card.toolCount !== undefined ? copy.coding.subagentCalls(card.toolCount) : undefined,
  ]
    .filter(Boolean)
    .join(' · ')
}

const sameText = (a: string, b: string) =>
  a.replace(/\s+/g, ' ').trim() === b.replace(/\s+/g, ' ').trim()

/** A subagent's card. */
export function subagentCard(sub: Subagent, turnRunning: boolean): SubagentCard {
  const title = subagentTitle(sub)
  const role = sub.role?.trim()
  const started = sub.startedAt ? Date.parse(sub.startedAt) : NaN
  const ended = sub.endedAt ? Date.parse(sub.endedAt) : NaN
  const phase = subagentPhase(sub, turnRunning)
  return {
    title,
    role: role && role !== title ? role : undefined,
    model: sub.model?.name?.trim() || sub.model?.id?.trim() || undefined,
    phase,
    ms: phase !== 'running' && ended >= started ? ended - started : undefined,
    toolCount: sub.toolCalls ?? (sub.coding.order.length || undefined),
    prompt: sub.prompt?.trim() || undefined,
    report: sub.report?.trim() || undefined,
    error: phase === 'failed' ? sub.error?.trim() || undefined : undefined,
  }
}

/** A delegating call's task: the `prompt` its input gives, read from the call's form or raw input. */
function delegatedTask(args: ArgsView | undefined): string | undefined {
  if (args?.view === 'form') {
    const field = args.fields.find((f) => f.name === 'prompt')
    return typeof field?.value === 'string' ? field.value.trim() || undefined : undefined
  }
  if (args?.view === 'raw' && isObject(args.input) && typeof args.input.prompt === 'string')
    return args.input.prompt.trim() || undefined
  return undefined
}

const DELEGATION_PHASES: Record<ToolPhase, SubagentPhase> = {
  going: 'running',
  asking: 'asking',
  done: 'done',
  failed: 'failed',
  declined: 'stopped',
  stopped: 'stopped',
  unknown: 'unknown',
}

/** A call that delegates to another agent, as a subagent's card: its description, the agent, the call's status. */
export function delegationCard(tool: CodingTool, turnRunning: boolean): SubagentCard {
  const delegation = tool.delegation
  const phase = DELEGATION_PHASES[toolPhase(tool.status)]
  const title = delegation?.description?.trim() || delegation?.agent || copy.coding.subagent
  return {
    title,
    role: delegation?.agent && delegation.agent !== title ? delegation.agent : undefined,
    phase: !turnRunning && (phase === 'running' || phase === 'asking') ? 'unknown' : phase,
    prompt: delegatedTask(tool.args),
    report: tool.output?.trim() || undefined,
  }
}

/**
 * A subagent's own work in order, as `turnLog` lays it out (its own subagents in their places). Its last message is left
 * out when it is the report it sent back, which its card shows.
 */
export function subagentLog(sub: Subagent, asking: ReadonlySet<string> = new Set()): LogEntry[] {
  const entries = turnLog(sub.coding, asking, 'subagent').entries
  const last = entries.at(-1)
  const report = sub.report?.trim()
  return report && last?.kind === 'text' && sameText(last.text, report)
    ? entries.slice(0, -1)
    : entries
}

/** Whether a person is being asked about a call of the subagent `id`, or of one it started (to any depth). */
export function subagentAsks(s: CodingState, id: string, asking: ReadonlySet<string>): boolean {
  if (!asking.size) return false
  const seen = new Set<string>()
  const asks = (subId: string): boolean => {
    if (seen.has(subId) || !Object.hasOwn(s.subagents, subId)) return false
    seen.add(subId)
    const coding = s.subagents[subId].coding
    return (
      coding.order.some((tool) => asking.has(tool)) ||
      coding.log.some((item) => item.kind === 'subagent' && asks(item.id))
    )
  }
  return asks(id)
}

/** The end of what the agent is thinking: its last few lines, cut from the front when long, emphasis marks dropped. */
export function thoughtTail(text: string): string {
  const lines = text
    .replace(/\*\*|__/g, '')
    .split('\n')
    .map((line) => line.trim())
    .filter(Boolean)
  const tail = lines.slice(-tuning.THOUGHT_TAIL_LINES).join('\n')
  return tail.length > tuning.THOUGHT_TAIL_CHARS
    ? `…${tail.slice(-tuning.THOUGHT_TAIL_CHARS).trimStart()}`
    : tail
}

/** Where a turn stands, for its timer row. */
export type TurnTime = 'running' | TurnOutcome

/**
 * The timer row's words: "Working for 1m 23s", "Worked for 2m 13s", "You stopped after 42s", "Failed after 12s", or
 * the same without a time when none is known.
 */
export function turnTimeLabel(state: TurnTime, ms: number | undefined): string {
  const t = ms === undefined || !Number.isFinite(ms) ? undefined : copy.coding.clock(ms)
  const words = copy.coding.turnTime[state]
  return t ? words.after(t) : words.plain
}

/** What a coding approval asks for, in its row: a command, a file change, or the call's own title. */
export function approvalWhat(tool: CodingTool): string {
  const kind = toolKind(tool)
  if (kind === 'execute') return copy.coding.wantsCommand
  if (kind === 'edit' || kind === 'delete' || kind === 'move') return copy.coding.wantsFileChange
  return relativize(tool.title?.trim() || tool.name?.trim() || copy.coding.unnamedTool)
}
