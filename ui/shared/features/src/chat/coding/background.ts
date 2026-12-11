/**
 * A harness turn's background phase (server: `oss/server/src/sessions/background/`): Claude Code's and Codex's subagents
 * go on working after the turn's answer, and the server keeps listening on the turn's connection. The phase is an A2A
 * task of its own (`background_task_id`, named on the turn's terminal `completed` frame), streamed in the same coding
 * frames a turn sends: its subagents' news, tagged with them, and the root's own work with no prompt (a cycle of the
 * agent's own, Claude Code's after a subagent ends), ending with a `completed` frame whose `metadata.background_ended`
 * says why. What it did is saved into the reply that launched it (`metadata.coding_agent.subagents`, rewritten as they
 * change, with `background_task_id` and, once over, `background_ended`) and each cycle as an assistant message of its
 * own (`metadata.coding_agent.background = {task_id, origin}`).
 *
 * Here: a phase's frames folded into what the page draws (`foldBackground`: the subagents' news, and the root's cycles),
 * that news laid over the launching turn's own subagents (`overlaySubagents`, `overlaySubagentFacts`), and the saved
 * shapes read back. Pure: no DOM, no fetch, no clock.
 */
import type { SseEvent } from '@nasiko/data-access/sse'
import {
  applyEvent,
  classifyFrame,
  emptyTurn,
  type BackgroundNote,
  type TurnState,
  type TypedEvent,
} from '../a2aReducer'
import {
  applyCoding,
  emptyCoding,
  subagentOf,
  taskOf,
  toolGoing,
  withTask,
  type CodingEvent,
  type CodingLogItem,
  type CodingState,
  type CodingTask,
  type CodingTool,
  type Subagent,
} from '../codingEvents'
import { codingAgentOf, isObject } from '../recorded'
import { tuning } from '../tuning'
import { agentTuning } from './agentTuning'
import type { ChatMessage } from '../types'
import type { SessionBackground } from './types'

/** One cycle of the agent's own on its root session: its text, thinking and calls, as a turn's are kept. */
export interface BackgroundCycle {
  key: string
  coding: CodingState
  /** The server's id for it (`metadata.background_cycle.cycle_id`), on a stream that marks its cycles. */
  id?: string
  /** What started it (`task-notification`, `backlog`, …), as its first frame said. */
  origin?: string
  startedAt?: string
  /** The assistant message it was saved as (`background_cycle_ended.message_id`): history's row replaces it. */
  messageId?: string
  /** Saved (its end marker came): the root's next work is another cycle. */
  closed?: boolean
  /** Frames of it were missed (it was joined mid-way, or the stream skipped `seq`s): its text is only its end. */
  partial?: boolean
}

/** A background phase as this page has followed it. */
export interface BackgroundState {
  /** Every frame folded as a turn's are: its task's state, the latest approval request, why it ended. */
  turn: TurnState
  /** The subagents' news: their facts, their own work and their approvals. The root's own work is in `cycles`. */
  subagents: CodingState
  /** The root's own cycles, in order. */
  cycles: BackgroundCycle[]
  /**
   * The phase's word on the calls its turn left open (`turn_call`: Codex leaves a command running when it answers),
   * by their ids: laid over that turn's own rows (`laterCalls`), never a cycle's work.
   */
  turnCalls: CodingState
  /**
   * The stream marks its cycles (`background_cycle`, `background_cycle_ended`): they are split where it says, never by
   * the fallback below.
   */
  marked: boolean
  /** Fallback, on a stream that marks none: a subagent went idle since the root last worked, so its next work is a new cycle. */
  breakCycle: boolean
  /** The highest `seq` seen (the phase numbers its own frames from 1): a later one past the next is a gap. */
  lastSeq: number
  /** Frames were missed and no cycle took that in yet: the root's next unmarked cycle is partial. */
  gap: boolean
}

export const emptyBackground = (): BackgroundState => ({
  turn: emptyTurn(),
  subagents: emptyCoding(),
  cycles: [],
  turnCalls: emptyCoding(),
  marked: false,
  breakCycle: false,
  lastSeq: 0,
  gap: false,
})

const TERMINAL = new Set(['completed', 'failed', 'canceled', 'rejected'])

/** Whether the phase's stream has ended (its terminal frame arrived). */
export const backgroundOver = (s: Pick<BackgroundState, 'turn'>): boolean =>
  TERMINAL.has(s.turn.taskState ?? '')

/** The root's own work (not a notice about a subagent): what opens or extends a cycle. */
function rootWork(e: CodingEvent): boolean {
  switch (e.kind) {
    case 'tool':
    case 'plan':
    case 'message':
    case 'thought':
      return !e.subagent
    case 'approval':
      return !e.approval.subagent && !e.approval.askedBy
    case 'changes':
      return true
    case 'mode':
      return e.frame.event !== 'applied'
    default:
      return false
  }
}

/** A subagent that stopped working: Claude Code runs a cycle of its own after one ends. */
const subagentEnded = (e: CodingEvent) =>
  e.kind === 'subagent' && (e.facts.state === 'idle' || !!e.facts.endedAt)

/** The cycle the root's work goes to now: the last one, unless it was saved or (fallback) broken off. */
const openCycle = (s: BackgroundState): BackgroundCycle | undefined => {
  const last = s.cycles.at(-1)
  return last && !last.closed && !s.breakCycle ? last : undefined
}

/** `s` with `e`, the root's own work, in its open cycle, or in a new one when none is open. */
function inCycle(s: BackgroundState, e: CodingEvent): BackgroundState {
  const open = openCycle(s)
  if (!open) {
    if (s.cycles.length >= agentTuning.MAX_BACKGROUND_CYCLES) return s
    // No mark opened it: on a marked stream (or after a gap) it began before this page saw it.
    const partial = s.gap || s.marked
    const cycle: BackgroundCycle = {
      key: `cycle-${s.cycles.length}`,
      coding: applyCoding(emptyCoding(), e),
      ...(partial ? { partial } : {}),
    }
    return { ...s, cycles: [...s.cycles, cycle], breakCycle: false, gap: false }
  }
  const cycle = { ...open, coding: applyCoding(open.coding, e) }
  return { ...s, cycles: [...s.cycles.slice(0, -1), cycle] }
}

/** A cycle the stream says starts: opened under its own id (once), before anything its first frame carries. */
function cycleStarted(
  s: BackgroundState,
  cycle: NonNullable<BackgroundNote['cycle']>,
): BackgroundState {
  if (
    s.cycles.some((c) => c.id === cycle.id) ||
    s.cycles.length >= agentTuning.MAX_BACKGROUND_CYCLES
  )
    return { ...s, marked: true }
  const opened: BackgroundCycle = {
    key: `cycle:${cycle.id}`,
    coding: emptyCoding(),
    id: cycle.id,
    origin: cycle.origin,
    startedAt: cycle.startedAt,
  }
  return { ...s, cycles: [...s.cycles, opened], marked: true, breakCycle: false, gap: false }
}

/**
 * A cycle the stream says was saved: closed, with the message it was saved as and (when its end says it) what started
 * it. One whose start this page never saw (joined mid-way, so it has no id) is the newest open cycle without one: it
 * takes the id.
 */
function cycleSavedAs(
  s: BackgroundState,
  saved: NonNullable<BackgroundNote['cycleEnded']>,
  origin: string | undefined,
): BackgroundState {
  const known = s.cycles.some((c) => c.id === saved.id)
  const adopted = known ? undefined : s.cycles.findLast((c) => !c.id && !c.closed)
  // The server may know what started a cycle only once it is saved (its start says `origin: null`).
  const close = (c: BackgroundCycle): BackgroundCycle => ({
    ...c,
    id: saved.id,
    closed: true,
    messageId: saved.messageId ?? c.messageId,
    origin: origin ?? c.origin,
  })
  return {
    ...s,
    marked: true,
    cycles: s.cycles.map((c) => (c.id === saved.id || c === adopted ? close(c) : c)),
  }
}

/**
 * `s` having seen `e`'s `seq`: one past the next means frames were missed (joined mid-way, or the stream skipped), so
 * the cycle open now is partial, and so is the next one no mark opens.
 */
function seen(s: BackgroundState, e: CodingEvent): BackgroundState {
  const seq = e.kind === 'mode' ? undefined : e.seq
  if (seq === undefined || seq <= s.lastSeq) return s
  if (seq === s.lastSeq + 1) return { ...s, lastSeq: seq }
  const open = openCycle(s)
  return {
    ...s,
    lastSeq: seq,
    gap: true,
    cycles: open ? s.cycles.map((c) => (c === open ? { ...c, partial: true } : c)) : s.cycles,
  }
}

function withCodingEvent(before: BackgroundState, e: CodingEvent): BackgroundState {
  // A replay (a new read gets the task's recent frames again, with their `seq`): what was folded once is not again.
  if (e.kind !== 'mode' && e.seq !== undefined && e.seq <= before.lastSeq) return before
  const s = seen(before, e)
  // A call the turn left open (Codex) going on: the turn's own call, never work of a cycle. Kept for that turn's rows;
  // its end is saved on the turn's reply too, which the page reads again once the phase is over.
  if (e.kind === 'tool' && e.turnCall)
    return {
      ...s,
      turnCalls: applyCoding(s.turnCalls, { ...e, seq: undefined, turnCall: undefined }),
    }
  if (rootWork(e)) return inCycle(s, e)
  // The mode a cycle runs in, said once at the phase's start: kept with the cycle that is open, if any.
  if (e.kind === 'mode') return openCycle(s) ? inCycle(s, e) : s
  if (e.kind === 'warning' || e.kind === 'error') return s
  return {
    ...s,
    subagents: applyCoding(s.subagents, e),
    breakCycle: s.breakCycle || (!s.marked && subagentEnded(e)),
  }
}

function withEvent(s: BackgroundState, e: TypedEvent): BackgroundState {
  // A coding event is folded once, where it belongs (a cycle, or the subagents' news), never into the turn's state too.
  if (e.type === 'coding') return withCodingEvent(s, e.event)
  const turn = applyEvent(s.turn, e)
  return turn === s.turn ? s : { ...s, turn }
}

/** One SSE event of the phase's stream folded in. An unreadable one is counted, as a turn's are. */
export function foldBackground(s: BackgroundState, ev: SseEvent): BackgroundState {
  if (ev.data === '[DONE]') return s
  let parsed: unknown
  try {
    parsed = JSON.parse(ev.data)
  } catch {
    return { ...s, turn: { ...s.turn, badFrames: s.turn.badFrames + 1 } }
  }
  // A resubscriber's first frame may be the task's snapshot (`task`): its state is folded as any status is.
  const events: TypedEvent[] =
    ev.event === 'error' ? [{ type: 'error', message: errorText(parsed) }] : classifyFrame(parsed)
  // A frame's own marks: a cycle starting opens before what the frame carries; one saved closes after it.
  const note = events.find((e) => e.type === 'status' && e.background)
  const marks = note?.type === 'status' ? note.background : undefined
  const opened = marks?.cycle ? cycleStarted(s, marks.cycle) : s
  const folded = events.reduce(withEvent, opened)
  return marks?.cycleEnded ? cycleSavedAs(folded, marks.cycleEnded, savedOrigin(parsed)) : folded
}

/** `metadata.background_cycle_ended.origin` of a phase's frame: what started the cycle it says was saved. */
function savedOrigin(parsed: unknown): string | undefined {
  const update = isObject(parsed) ? parsed.statusUpdate : undefined
  const metadata = isObject(update) ? update.metadata : undefined
  const ended = isObject(metadata) ? metadata.background_cycle_ended : undefined
  const origin = isObject(ended) ? ended.origin : undefined
  return typeof origin === 'string' && origin ? origin : undefined
}

/** An `event: error` frame's words (`{error: "..."}` or `{error: {message}}`). */
function errorText(parsed: unknown): string {
  const error = isObject(parsed) ? parsed.error : parsed
  if (typeof error === 'string') return error
  return isObject(error) && typeof error.message === 'string' ? error.message : 'error'
}

/** Why a phase ended: the contract's words (`background_ended.reason`), or `ended` for a word it doesn't use. */
export type BackgroundEnd = 'done' | 'handed_over' | 'timed_out' | 'idle' | 'stopped' | 'ended'

/** The contract's words, each read as itself. */
const CONTRACT_ENDS: readonly BackgroundEnd[] = [
  'done',
  'handed_over',
  'timed_out',
  'idle',
  'stopped',
]

/**
 * Tolerated aliases: the words a server from before the contract wrote (`sessions/background/phase.rs` `PhaseEnd`).
 * `closed` (its connection closed, or another reader took it) and `lease_lost` (deleted, suspended or reset) say no
 * more than that it ended.
 */
const OLD_ENDS: Readonly<Record<string, BackgroundEnd>> = {
  finished: 'done',
  yielded: 'handed_over',
  max_duration: 'timed_out',
  closed: 'ended',
  lease_lost: 'ended',
}

/** `background_ended.reason` as one of the words the page says. */
export function backgroundEnd(reason: string | null | undefined): BackgroundEnd {
  if (!reason) return 'ended'
  const said = CONTRACT_ENDS.find((end) => end === reason)
  if (said) return said
  return Object.hasOwn(OLD_ENDS, reason) ? OLD_ENDS[reason] : 'ended'
}

/** What a launching reply says of its background phase: its task, and why it ended once it has. */
export interface SavedBackground {
  taskId: string
  ended: BackgroundEnd | null
}

/** The background phase a turn's saved replies launched (the newest one that names one), if any. */
export function launchedBackground(replies: readonly ChatMessage[]): SavedBackground | null {
  for (const m of [...replies].reverse()) {
    const coding = codingAgentOf(m.metadata)
    const taskId = typeof coding?.background_task_id === 'string' ? coding.background_task_id : ''
    if (!taskId) continue
    const ended = isObject(coding?.background_ended) ? coding.background_ended : null
    return {
      taskId,
      ended: ended ? backgroundEnd(typeof ended.reason === 'string' ? ended.reason : null) : null,
    }
  }
  return null
}

/** A cycle of the agent's own, saved as an assistant message of its own: its phase and what started it. */
export interface CycleTag {
  taskId: string | null
  /** `task-notification` (a subagent ended), `backlog` (sent while no client was attached), or the agent's own. */
  origin: string
}

/** `m`'s cycle tag (`metadata.coding_agent.background`), or null for any other message. */
export function cycleTag(m: Pick<ChatMessage, 'role' | 'metadata'>): CycleTag | null {
  if (m.role !== 'assistant') return null
  const tag = codingAgentOf(m.metadata)?.background
  if (!isObject(tag)) return null
  return {
    taskId: typeof tag.task_id === 'string' && tag.task_id ? tag.task_id : null,
    origin: typeof tag.origin === 'string' ? tag.origin : '',
  }
}

/**
 * The session's own word on a running phase's subagents and background commands, as facts to lay over a turn's
 * (`overlaySubagentFacts`).
 */
export function sessionBackgroundNews(
  bg: Pick<SessionBackground, 'task_id' | 'since' | 'subagents'> &
    Partial<Pick<SessionBackground, 'tasks'>>,
): CodingState {
  const subagents: Record<string, Subagent> = {}
  const order: string[] = []
  for (const row of bg.subagents) {
    if (Object.hasOwn(subagents, row.id) || order.length >= tuning.MAX_SUBAGENTS) continue
    const model =
      typeof row.model === 'string'
        ? { name: row.model }
        : row.model && (row.model.id || row.model.name)
          ? { id: row.model.id ?? undefined, name: row.model.name ?? undefined }
          : undefined
    subagents[row.id] = {
      id: row.id,
      parentId: row.parent_id ?? null,
      title: row.title ?? undefined,
      role: row.agent_type ?? undefined,
      state: row.state ?? undefined,
      model,
      startedAt: row.started_at ?? undefined,
      endedAt: row.ended_at ?? undefined,
      coding: emptyCoding(),
    }
    order.push(row.id)
  }
  let news: CodingState = { ...emptyCoding(), subagents, subagentOrder: order }
  for (const row of bg.tasks ?? []) {
    if (row.kind === 'turn') continue
    news = withTask(news, {
      id: row.id,
      kind: row.kind ?? undefined,
      name: row.name ?? undefined,
      description: row.description ?? undefined,
      state: row.state ?? undefined,
      toolCallId: row.tool_call_id ?? undefined,
      parentId: row.parent_id ?? null,
      startedAt: row.started_at ?? undefined,
      endedAt: row.ended_at ?? undefined,
    })
  }
  return news
}

const own = <T>(record: Record<string, T>, key: string): T | undefined =>
  Object.hasOwn(record, key) ? record[key] : undefined

/** The earlier of two instants as the server wrote them (one that doesn't parse loses to one that does). */
function earliest(a: string | undefined, b: string | undefined): string | undefined {
  if (!a || !b) return a ?? b
  const [ta, tb] = [Date.parse(a), Date.parse(b)]
  if (Number.isNaN(tb)) return a
  return Number.isNaN(ta) || tb < ta ? b : a
}

/**
 * What a later word says of a subagent laid over what was known: its fields that it sets; never its parent. Its start
 * stays the earliest known and its call count the largest (a phase seeded from its turn may say less of either).
 */
function laterFacts(known: Subagent, news: Subagent): Subagent {
  const said = Object.fromEntries(
    Object.entries(news).filter(
      ([key, value]) => value !== undefined && key !== 'coding' && key !== 'parentId',
    ),
  )
  const merged: Subagent = { ...known, ...said, coding: known.coding }
  const startedAt = earliest(known.startedAt, news.startedAt)
  if (startedAt !== undefined) merged.startedAt = startedAt
  if (known.toolCalls !== undefined && news.toolCalls !== undefined)
    merged.toolCalls = Math.max(known.toolCalls, news.toolCalls)
  return merged
}

/**
 * A subagent's call id without what says where it was kept: a saved reply's is `<message>:<subagent>:<call>`
 * (`codingLog.ts` `savedSubagent`), the stream's `<subagent>:<call>`; both end in what follows the subagent's id.
 */
function callTail(id: string, subagentId: string): string {
  const at = id.lastIndexOf(`${subagentId}:`)
  return at < 0 ? id : id.slice(at + subagentId.length + 1)
}

/**
 * The calls of `later` matched to `known`'s: by id, or the same call as another place kept it (a saved reply's, the
 * stream's, another turn's saved reply's), by what follows the subagent's id in both.
 */
function sameCall(known: CodingState, id: string, subagentId: string): string | undefined {
  if (Object.hasOwn(known.tools, id)) return id
  const tail = callTail(id, subagentId)
  return known.order.find((k) => k.endsWith(`:${id}`) || callTail(k, subagentId) === tail)
}

/** A subagent's own work: `known`'s, then what `later` adds (calls it already had are updated in place). */
function laterWork(known: CodingState, later: CodingState, subagentId: string): CodingState {
  let tools = known.tools
  let order = known.order
  const placed = new Set<string>()
  for (const id of later.order) {
    const tool = own(later.tools, id)
    if (!tool) continue
    const match = sameCall(known, id, subagentId)
    if (match) {
      placed.add(id)
      tools = { ...tools, [match]: { ...own(tools, match), ...tool, id: match } as CodingTool }
    } else if (order.length < tuning.MAX_CODING_TOOLS) {
      tools = { ...tools, [id]: tool }
      order = [...order, id]
    }
  }
  const nested = new Set(known.log.flatMap((i) => (i.kind === 'subagent' ? [i.id] : [])))
  const added = later.log.filter(
    (item: CodingLogItem) =>
      !(item.kind === 'tool' && (placed.has(item.id) || !Object.hasOwn(tools, item.id))) &&
      !(item.kind === 'subagent' && nested.has(item.id)),
  )
  return {
    ...known,
    tools,
    order,
    log: [...known.log, ...added].slice(0, tuning.MAX_CODING_LOG),
    approvals: { ...known.approvals, ...later.approvals },
    plan: later.plan ?? known.plan,
    thoughts: `${known.thoughts}${later.thoughts}`.slice(-tuning.MAX_THOUGHT_CHARS),
    latest: later.latest ?? known.latest,
  }
}

/** `s` with a subagent it did not know, nested in its parent's log when it knows that one, else for `turnLog` to place. */
function adopt(s: CodingState, sub: Subagent): CodingState {
  if (s.subagentOrder.length >= tuning.MAX_SUBAGENTS) return s
  const subagents = { ...s.subagents, [sub.id]: sub }
  const order = [...s.subagentOrder, sub.id]
  const parent =
    sub.parentId && sub.parentId !== sub.id ? own(s.subagents, sub.parentId) : undefined
  if (!parent || parent.coding.log.some((i) => i.kind === 'subagent' && i.id === sub.id))
    return { ...s, subagents, subagentOrder: order }
  const log = [...parent.coding.log, { kind: 'subagent' as const, id: sub.id }]
  return {
    ...s,
    subagents: { ...subagents, [parent.id]: { ...parent, coding: { ...parent.coding, log } } },
    subagentOrder: order,
  }
}

type Merge = (known: Subagent, news: Subagent) => Subagent

function overlay(base: CodingState, over: CodingState, merge: Merge): CodingState {
  if (!over.subagentOrder.length && !Object.keys(over.approvals).length && !over.taskOrder.length)
    return base
  let s = base
  for (const id of over.subagentOrder) {
    const news = subagentOf(over, id)
    if (!news) continue
    const known = subagentOf(s, id)
    s = known ? { ...s, subagents: { ...s.subagents, [id]: merge(known, news) } } : adopt(s, news)
  }
  // A later word on a background command replaces what was known of it, its start kept the earliest.
  for (const id of over.taskOrder) {
    const news = taskOf(over, id)
    if (news) s = withTask(s, news)
  }
  return { ...s, approvals: { ...s.approvals, ...over.approvals } }
}

/**
 * `over`'s subagents (a background phase's news) laid over a turn's own: what it says of a known one replaces what was
 * known, its own work is added to what that one had done, and one the turn never saw joins it. Their approvals join the
 * turn's, so a request a subagent asked for in the background is drawn in that subagent's row. Its background commands
 * are laid over the turn's the same way. `base` is never mutated.
 */
export const overlaySubagents = (base: CodingState, over: CodingState): CodingState =>
  overlay(base, over, (known, news) => ({
    ...laterFacts(known, news),
    coding: laterWork(known.coding, news.coding, known.id),
  }))

/**
 * `over`'s word on each subagent (a saved snapshot, the session's own) laid over a turn's: only the facts of one the turn
 * knows (its own calls stay the turn's, fuller than a snapshot's); one it does not know joins it whole.
 */
export const overlaySubagentFacts = (base: CodingState, over: CodingState): CodingState =>
  overlay(base, over, laterFacts)

/** The same root call, kept under its stream id or a saved reply's `<message>:<call>`. */
const sameRootCall = (a: string, b: string) => a === b || a.endsWith(`:${b}`) || b.endsWith(`:${a}`)

/** A status a call ends on, as the stream or a saved reply says it (a saved call with no result reads `unknown`). */
const FINAL_STATUSES = new Set(['completed', 'failed', 'rejected', 'canceled', 'expired'])

/**
 * `base`'s own calls with `later`'s word on them, matched by id: a background phase's news of the calls its turn left
 * open (`turn_call`), or, with `finalOnly`, a saved reply's final status over a call this tab last saw still going. A call
 * `base` doesn't have is not added; a subagent's calls are not looked at.
 */
export function laterCalls(base: CodingState, later: CodingState, finalOnly = false): CodingState {
  let tools = base.tools
  for (const id of later.order) {
    const news = own(later.tools, id)
    const key = news && base.order.find((k) => sameRootCall(k, id))
    const known = key ? own(tools, key) : undefined
    if (!news || !key || !known) continue
    if (finalOnly && !(toolGoing(known.status) && FINAL_STATUSES.has(news.status ?? ''))) continue
    const said = finalOnly
      ? { status: news.status }
      : Object.fromEntries(
          Object.entries(news).filter(([k, v]) => v !== undefined && k !== 'id' && k !== 'history'),
        )
    const status = said.status as string | undefined
    const history =
      status && status !== known.history?.at(-1)
        ? [...(known.history ?? []), status].slice(-20)
        : known.history
    tools = { ...tools, [key]: { ...known, ...said, id: key, history } }
  }
  return tools === base.tools ? base : { ...base, tools }
}

/** Who an approval is about: the subagent it names, or the one that asked. */
const approvalOf = (a: CodingState['approvals'][string]): string | undefined =>
  a.subagent ?? a.askedBy?.id

/**
 * `s`'s subagents that `keep` takes (and their approvals), and its background commands that `keepTask` takes, as news to
 * lay over another turn (`overlaySubagents`); null when it takes none. Nothing of the turn's own work comes with them.
 */
export function pickSubagents(
  s: CodingState,
  keep: (id: string) => boolean,
  keepTask: (id: string) => boolean = () => false,
): CodingState | null {
  const order = s.subagentOrder.filter(keep)
  const taskOrder = s.taskOrder.filter(keepTask)
  if (!order.length && !taskOrder.length) return null
  const subagents: Record<string, Subagent> = {}
  for (const id of order) {
    const sub = subagentOf(s, id)
    if (sub) subagents[id] = sub
  }
  const tasks: Record<string, CodingTask> = {}
  for (const id of taskOrder) {
    const task = taskOf(s, id)
    if (task) tasks[id] = task
  }
  const approvals = Object.fromEntries(
    Object.entries(s.approvals).filter(([, a]) => {
      const who = approvalOf(a)
      return who !== undefined && keep(who)
    }),
  )
  return { ...emptyCoding(), subagents, subagentOrder: order, approvals, tasks, taskOrder }
}

/**
 * `s` without the subagents `hidden` names (another turn shows them: one carried into a later turn stays with the turn
 * that first had it): gone from its subagents and from every log that placed them. Their approvals stay, so a request
 * still finds its card.
 */
export function withoutSubagents(s: CodingState, hidden: readonly string[]): CodingState {
  const gone = new Set(hidden.filter((id) => Object.hasOwn(s.subagents, id)))
  if (!gone.size) return s
  const placed = (log: readonly CodingLogItem[]) =>
    log.filter((i) => !(i.kind === 'subagent' && gone.has(i.id)))
  const subagents: Record<string, Subagent> = {}
  const order = s.subagentOrder.filter((id) => !gone.has(id))
  for (const id of order) {
    const sub = subagentOf(s, id)
    if (sub) subagents[id] = { ...sub, coding: { ...sub.coding, log: placed(sub.coding.log) } }
  }
  return { ...s, subagents, subagentOrder: order, log: placed(s.log) }
}

/**
 * Whether history holds a live cycle, on a stream that marks none: a saved message of its phase with the same text (or,
 * for a cycle joined mid-way, ending with what this page saw of it), or one that kept one of its calls (a cycle's calls
 * are saved by their own ids, `tool_calls[].id`).
 */
export function cycleSaved(cycle: BackgroundCycle, saved: readonly ChatMessage[]): boolean {
  const text = cycle.coding.reply.trim()
  return saved.some((m) => {
    const content = m.content.trim()
    if (text && (cycle.partial ? content.endsWith(text) : content === text)) return true
    const calls: unknown = codingAgentOf(m.metadata)?.tool_calls
    return (
      Array.isArray(calls) &&
      (calls as unknown[]).some(
        (c) => isObject(c) && typeof c.id === 'string' && cycle.coding.order.includes(c.id),
      )
    )
  })
}
