/**
 * The `chat` mock group (plan §11): chats, messages, requests and the a2a stream, mirroring
 * nasiko-server at cb3aaf0c. Every quirk below is the server's, marked with the §10 item that
 * would remove it. State lives in memory; `resetChatMock()` drops it between tests.
 */
import { http, HttpResponse, type HttpHandler } from 'msw'
import type {
  ChatMessage,
  ChatSessionRow,
  FilePart,
  HitlDto,
  HitlKind,
} from '@nasiko/features/chat/types'
import type { FlowStep } from '@nasiko/features/chat/activity'
import type { ChatModelView } from '@nasiko/features/chat/api'
import {
  CODING_SESSION_TITLE,
  RATE_LIMIT_BODY,
  TRUNCATION_MARKER,
  isCodingApproval,
} from '@nasiko/features/chat/serverContract'
import { SHOWCASE_SESSION } from './observability'
import { SPAWN_CALLS } from './subagents'
import type { CodingSessionHandle } from './codingSessions'
import {
  AGENT_1,
  AGENT_2,
  artifact,
  CHAT_SCENARIOS,
  CODING_HARNESS,
  CODING_SANDBOX_START_MS,
  CODING_SESSION,
  CODING_SESSION_LIMIT_TEXT,
  CODING_BACKGROUND_APPROVAL_PHASE,
  CODING_BACKGROUND_CARRIED_PHASE,
  CODING_BACKGROUND_COMMANDS_PHASE,
  CODING_BACKGROUND_PHASE,
  CODING_BG_TASK,
  CODING_HITL,
  CODING_TASK,
  CODING_TS,
  codingBackgroundApprovalSettled,
  codingBackgroundEnded,
  codingBackgroundStopNote,
  codingBackgroundStopped,
  codingCanceledFrame,
  codingSandboxFrame,
  codingSteeredFrame,
  codingSubagentApprovalSettled,
  failedWith,
  isCodingScenario,
  ROUTED_TRACE,
  chainedQuestion,
  routedChainedContinuation,
  routedContinuation,
  routedReplyOf,
  routedUsage,
  SCENARIO_TRACE,
  serverTurnResponse,
  sseResponse,
  status,
  turnSubscribers,
  type BackgroundFrame,
  type ChatScenario,
  type CodingScenario,
  type MockFrame,
} from './chat'

interface StoredChat {
  row: ChatSessionRow
  messages: ChatMessage[]
  hitl: HitlDto[]
  /** What each coding request was asked with, so a later turn can ask it again (`noteCodingAsk`). */
  asks?: Map<string, AskedWith>
  /** Each subagent's latest facts and each call's awaiting-approval event, from the same frames. */
  subagentFacts?: Map<string, Record<string, unknown>>
  toolAsks?: Map<string, Record<string, unknown>>
  /**
   * Requests a background phase carried and handed over (contract revision 2): still pending, the same id; the next
   * turn asks them again on its own stream, or delivers an answer given in the gap.
   */
  carried?: Set<string>
}

/** A coding request as it was asked: its question, and its approval event on the stream (who asked, about which call). */
interface AskedWith {
  question: unknown
  approval?: Record<string, unknown>
}

/** Keep what a coding frame's data part says of a request, a subagent or a call waiting on one (`AskedWith`). */
function noteCodingAsk(c: StoredChat, d: Record<string, unknown>) {
  if (d.event === 'subagent' && typeof d.id === 'string')
    (c.subagentFacts ??= new Map()).set(d.id, d)
  if (d.event === 'tool' && typeof d.tool_id === 'string' && d.status === 'awaiting_approval')
    (c.toolAsks ??= new Map()).set(d.tool_id, d)
  const asks = (c.asks ??= new Map())
  if (d.event === 'approval' && typeof d.hitl_id === 'string' && d.status === 'pending')
    asks.set(d.hitl_id, { question: asks.get(d.hitl_id)?.question ?? null, approval: d })
  if (d.type === 'hitl' && typeof d.id === 'string')
    asks.set(d.id, { ...asks.get(d.id), question: d.question })
}

export interface ChatMockContext {
  loggedIn(): boolean
  userId(): string
  now(): number
  /** Agents the viewer can use: id → {name, running}. */
  agents(): { id: string; name: string; running: boolean }[]
  /** `?mock=` chat scenario (full mock mode only), or a test override. */
  scenario(): ChatScenario | null
  /** A trace the observability mock knows, so View trace opens a real waterfall. */
  traceId?(): string | null
  /** The viewer's username: the list prefixes harness agent names with it (routes.rs, §2.2). */
  username?(): string
  /** A coding-harness agent the viewer owns, for the recorded chats (v1c P-5). */
  harness?(): { id: string; name: string } | null
  /** `?mock=` page variants in the comma list (v1c DX1), e.g. `many-chats`. */
  hasVariant?(v: string): boolean
  /** The mock `me` is a superuser (the seed admin by default; `?superuser=0` or `configureMocks({ superuser })`). */
  superuser?(): boolean
  /**
   * The coding-sessions mock's session behind a coding chat (mocks/codingSessions.ts `codingSessionHandle`): the sandbox
   * state a turn starts and the turn it runs. Null for any other chat; without it the chat row's `runtime_state` stands in.
   */
  codingSession?(sessionId: string): CodingSessionHandle | null
  /**
   * Called once as the chats are seeded: the coding-sessions mock adds its seeded session there (`?mock=coding-session`,
   * mocks/codingSessions.ts `seedCodingSession`), whose chat it writes back through `chatMockOpenCodingSession`.
   */
  seedCoding?(): void
}

const withTrace = (ctx: ChatMockContext, frames: MockFrame[]): MockFrame[] => {
  const real = ctx.traceId?.()
  if (!real) return frames
  return frames.map((f) =>
    f.data === undefined
      ? f
      : {
          ...f,
          data: JSON.parse(JSON.stringify(f.data).replaceAll(SCENARIO_TRACE, real)) as unknown,
        },
  )
}

/** A resolved routed request's continuation: it ran (and saved) at resolve time; a reconnect only replays it. */
interface Continuation {
  frames: MockFrame[]
  truncated: boolean
  expired: boolean
}

let chats = new Map<string, StoredChat>()
let seeded = false
let fixedScenario: ChatScenario | null = null
let saveFails = false
/** The `failed` scenario's failure text, when a test sets its own. */
let failureText: string | null = null
let counter = 0
let createDelayMs: number | null = null
/** `GET /api/flows/{trace_id}` steps, per routed turn (flows.rs). */
let flows = new Map<string, FlowStep[]>()
/** When each routed turn's flow started and its chat, for the server's `{flow, steps}` shape (flows.rs `Flow`). */
let flowMeta = new Map<string, { at: number; sessionId: string; title: string | null }>()
let continuations = new Map<string, Continuation>()
/** Every reconnect a test made, by hitl id. */
let reconnects: string[] = []
/** The opt-in 60-row rail seed (v1c P-5); `?mock=many-chats` in the browser. */
let manyChats = false
/** 60 recorded sessions today (v1c §5.7, DS12); `?mock=many-recorded`. */
let manyRecorded = false
/** The opt-in Waiting seeds (v1c §5.11); `?mock=waiting`. */
let waiting = false
/** Pending rows outside any of the viewer's chats: a `maf` step and another user's request (§2.1). */
let standalonePending: { row: HitlDto; othersOnly: boolean }[] = []
/** `pending-flaky`: polls answered so far (success once, fail the next 3, then work). */
let pendingPolls = 0
/**
 * Coding turns by task id (sessions/tasks.rs): the running one, which `tasks/cancel` cuts short, and finished ones,
 * which it refuses.
 */
let codingTasks = new Map<
  string,
  {
    sessionId: string
    agentId: string
    live: boolean
    /** Cuts the turn's stream short: its `canceled` frame goes out in place of what is left. */
    cancel: AbortController
    /** Ends the turn: no longer running, and what the agent said so far is saved. */
    end(): void
    /** `tasks/resubscribe`'s readers: the frames from when each joined. */
    subscribers: ReturnType<typeof turnSubscribers>
    /** A message sent while it works (`POST …/steer`): saved as a steered user row and said on its stream. */
    steer(text: string): { message_id: string; turn_task_id: string }
  }
>()

/**
 * Starts a coding turn on a session as another reader would (another tab, the CLI, this page before a reload): the
 * user row saved, then the turn run with nobody reading its stream, so only `tasks/resubscribe` shows it. Each frame
 * waits `stretchMs` more than its scenario says. Set by `chatHandlers`; the task's id, or null when the chat is unknown.
 */
let startCodingTurn:
  | ((
      sessionId: string,
      text: string,
      stretchMs: number,
      scenario?: CodingScenario,
    ) => string | null)
  | null = null
/**
 * Background phases by their task id (sessions/background/): the subagents a turn left at work, their frames played on
 * the server's clock to `tasks/resubscribe`'s readers, folded into the launching reply's saved subagents and the
 * session's `background`, the agent's own cycles saved as messages. `stop`, `stopAll` (`tasks/cancel`) and `handOver` (a
 * new message) end them early.
 */
interface BackgroundTask {
  sessionId: string
  agentId: string
  live: boolean
  subscribers: ReturnType<typeof turnSubscribers>
  /** Asks one subagent to stop (`POST …/subagents/{id}/stop`). */
  stop(subagentId: string): 'asked' | 'not_found' | 'not_running'
  /** Stops every subagent still at work, then ends `stopped` (`tasks/cancel`); false when it had ended. */
  stopAll(): boolean
  /** A new message takes the session over: the phase ends `handed_over` at once. */
  handOver(): void
  /** Ends it with nothing more sent (a reset). */
  dispose(): void
}
let backgroundTasks = new Map<string, BackgroundTask>()
/** The latest frames a phase sends a new reader first (its replay; the real server keeps 512 or 2 MB). */
const BACKGROUND_REPLAY_FRAMES = 512
/** Each background frame waits this much beyond its script's delay, so a person can watch the agents work. */
const BACKGROUND_STRETCH_MS = 600
let backgroundStretchMs = BACKGROUND_STRETCH_MS
/**
 * Tests: how many more of their scripts' frames the background phases may send (null: no limit). A phase at the limit
 * waits until the test lets more go (`chatMockPlayBackground`); what a stop, Stop all or a new message makes it say
 * still goes out, so those stay the server's answer.
 */
let backgroundAllowed: number | null = null
/** Phases waiting at the limit: woken when more may go. */
const backgroundWaiters = new Set<() => void>()

/** `coding-turn-running`'s turn: this much more per frame, about 20 s in all; tests shorten it (`configureChatMock`). */
const RUNNING_TURN_STRETCH_MS = 1_200
let runningTurnStretchMs = RUNNING_TURN_STRETCH_MS

/** Tests, and `?mock=coding-turn-running`: a coding turn already running when the page loads (`startCodingTurn`). */
export const chatMockStartCodingTurn = (
  sessionId: string,
  text: string,
  stretchMs = runningTurnStretchMs,
  /** The turn's script; the page's `?mock=` scenario (or the test's) when unset. */
  scenario?: CodingScenario,
) => startCodingTurn?.(sessionId, text, stretchMs, scenario) ?? null

/** What a chat's model pick is judged against: who decides, and the models offered when the viewer does. */
export type ChatModelOffer = Pick<ChatModelView, 'decided_by' | 'models' | 'default'>
type ModelPick = { model: string | null; effort: string | null }

/** Each chat's pick (`PUT /api/chat/sessions/{id}/model`, or the create call's `model` and `effort`). */
let modelPicks = new Map<string, ModelPick>()
/**
 * An edition's answer to "who decides the model of a chat with this agent" (null: none chosen). Set once by a layer
 * that governs model access, so it is wiring and `resetChatMock` keeps it.
 * Without one the core answers `none`: nothing to pick.
 */
let modelOffer: ((agentId: string | null) => ChatModelOffer) | null = null
export const setChatModelOffer = (offer: ((agentId: string | null) => ChatModelOffer) | null) => {
  modelOffer = offer
}
const EFFORTS = ['low', 'medium', 'high']

export function resetChatMock() {
  runningTurnStretchMs = RUNNING_TURN_STRETCH_MS
  chats = new Map()
  modelPicks = new Map()
  seeded = false
  fixedScenario = null
  saveFails = false
  failureText = null
  counter = 0
  createDelayMs = null
  flows = new Map()
  flowMeta = new Map()
  continuations = new Map()
  reconnects = []
  manyChats = false
  manyRecorded = false
  waiting = false
  standalonePending = []
  pendingPolls = 0
  for (const t of codingTasks.values()) t.cancel.abort()
  codingTasks = new Map()
  for (const bg of backgroundTasks.values()) bg.dispose()
  backgroundTasks = new Map()
  backgroundStretchMs = BACKGROUND_STRETCH_MS
  backgroundAllowed = null
}

/**
 * Tests: let the background phases send `frames` more of their scripts' frames, or (none given) the rest of them, at
 * their own pace. Held with `configureChatMock({ backgroundHeld: true })`.
 */
export function chatMockPlayBackground(frames?: number) {
  backgroundAllowed = frames === undefined ? null : (backgroundAllowed ?? 0) + frames
  for (const wake of [...backgroundWaiters]) wake()
}

/** Tests: the background phases started so far, oldest first, and whether each still runs. */
export const chatMockBackgroundTasks = () =>
  [...backgroundTasks.entries()].map(([taskId, t]) => ({
    taskId,
    sessionId: t.sessionId,
    live: t.live,
  }))

/**
 * `POST /api/sessions/{id}/subagents/{subagent_id}/stop` (mocks/codingSessions.ts, contract revision 2): the session's
 * live background phase asks that subagent to stop. `not_running` when it had ended, `unreachable` when the session
 * recorded it at work but no live phase follows it, `not_found` when the session never knew it (during a phase, an id
 * not in its snapshot yet is still asked).
 */
export function chatMockStopSubagent(
  sessionId: string,
  subagentId: string,
): 'asked' | 'not_found' | 'not_running' | 'unreachable' {
  let phaseRuns = false
  for (const bg of backgroundTasks.values()) {
    if (bg.sessionId !== sessionId || !bg.live) continue
    phaseRuns = true
    const said = bg.stop(subagentId)
    if (said !== 'not_found') return said
  }
  // No live phase knows it: what the session saved of it says whether it ended or nothing follows it now.
  const saved = chatMockSubagent(sessionId, subagentId)
  if (saved) return saved.state === 'idle' || saved.ended_at ? 'not_running' : 'unreachable'
  // During a phase, an id not in its snapshot yet is still asked (contract revision 2); else it was never known.
  return phaseRuns ? 'asked' : 'not_found'
}

/** One of a chat's subagents as its newest saved reply keeps it (`coding_agent.subagents[]`), or null. */
export function chatMockSubagent(
  sessionId: string,
  subagentId: string,
): Record<string, unknown> | null {
  const messages = chats.get(sessionId)?.messages ?? []
  for (const m of [...messages].reverse()) {
    const coding = (m.metadata as { coding_agent?: { subagents?: unknown } } | null | undefined)
      ?.coding_agent
    const subs = Array.isArray(coding?.subagents) ? (coding.subagents as unknown[]) : []
    const found = subs.find(
      (x): x is Record<string, unknown> =>
        !!x && typeof x === 'object' && (x as { id?: unknown }).id === subagentId,
    )
    if (found) return found
  }
  return null
}

/** `POST /api/sessions/{id}/steer` (mocks/codingSessions.ts): the session's running turn takes it; null with none. */
export const chatMockSteer = (sessionId: string, text: string) =>
  [...codingTasks.values()].find((t) => t.live && t.sessionId === sessionId)?.steer(text) ?? null

/** Tests: the coding turns dispatched so far, oldest first, and whether each still runs. */
export const chatMockCodingTasks = () =>
  [...codingTasks.entries()].map(([taskId, t]) => ({
    taskId,
    sessionId: t.sessionId,
    agentId: t.agentId,
    live: t.live,
  }))

/** Tests: force a stream scenario, make assistant saves fail with a 500, or delay create. */
export function configureChatMock(opts: {
  scenario?: ChatScenario | null
  saveFails?: boolean
  createDelayMs?: number | null
  manyChats?: boolean
  manyRecorded?: boolean
  waiting?: boolean
  /** The agent's own words when the `failed` scenario ends (e.g. an error a layer recognises). */
  failureText?: string | null
  /** How much each frame of a turn started by `chatMockStartCodingTurn` waits beyond its scenario's delay. */
  runningTurnStretchMs?: number
  /** How much each frame of a background phase waits beyond its script's delay (0 in fast tests). */
  backgroundStretchMs?: number
  /** Background phases send nothing of their scripts until the test lets them (`chatMockPlayBackground`). */
  backgroundHeld?: boolean
}) {
  if (opts.backgroundStretchMs !== undefined) backgroundStretchMs = opts.backgroundStretchMs
  if (opts.backgroundHeld !== undefined) backgroundAllowed = opts.backgroundHeld ? 0 : null
  if (opts.runningTurnStretchMs !== undefined) runningTurnStretchMs = opts.runningTurnStretchMs
  if (opts.failureText !== undefined) failureText = opts.failureText
  if (opts.waiting !== undefined) waiting = opts.waiting
  if (opts.manyChats !== undefined) manyChats = opts.manyChats
  if (opts.manyRecorded !== undefined) manyRecorded = opts.manyRecorded
  if (opts.scenario !== undefined) fixedScenario = opts.scenario
  if (opts.saveFails !== undefined) saveFails = opts.saveFails
  if (opts.createDelayMs !== undefined) createDelayMs = opts.createDelayMs
}

/** Tests: the messages the "server" holds for a chat, and the reconnects made. */
export const chatMockMessages = (sessionId: string): ChatMessage[] => [
  ...(chats.get(sessionId)?.messages ?? []),
]
export const chatMockReconnects = (): string[] => [...reconnects]
/** A chat's stored requests, live (tests set server-side fields such as `resume_status`). */
export const chatMockRequests = (sessionId: string): HitlDto[] => chats.get(sessionId)?.hitl ?? []

const isRoutedScenario = (sc: ChatScenario | null | undefined): sc is ChatScenario =>
  !!sc && (sc.startsWith('routed-') || sc === 'create-slow')

/** A coding turn's frames with its own ids, harness, time and approval id in place of the scenario's placeholders. */
function codingFrames(
  frames: readonly MockFrame[],
  ids: {
    taskId: string
    sessionId: string
    harness: string
    ts: string
    hitlId?: string
    bgTaskId?: string
  },
): MockFrame[] {
  const start = Date.parse(ids.ts)
  return frames.map((f) =>
    f.data === undefined
      ? f
      : {
          ...f,
          data: JSON.parse(
            JSON.stringify(f.data)
              .replaceAll(CODING_TASK, ids.taskId)
              .replaceAll(CODING_SESSION, ids.sessionId)
              .replaceAll(CODING_HARNESS, ids.harness)
              .replaceAll(CODING_HITL, ids.hitlId ?? CODING_HITL)
              .replaceAll(CODING_BG_TASK, ids.bgTaskId ?? CODING_BG_TASK)
              .replace(/@coding-ts\+(\d+)@/g, (_, ms: string) => iso(start + Number(ms)))
              .replaceAll(CODING_TS, ids.ts),
          ) as unknown,
        },
  )
}

/** `frames` with every coding event's `seq` moved on by `by` (a turn that takes something up before its own work). */
function shiftSeq(frames: readonly MockFrame[], by: number): MockFrame[] {
  if (!by) return [...frames]
  return frames.map((f) =>
    f.data === undefined
      ? f
      : {
          ...f,
          data: JSON.parse(
            JSON.stringify(f.data).replace(
              /"seq":(\d+)/g,
              (_, n: string) => `"seq":${Number(n) + by}`,
            ),
          ) as unknown,
        },
  )
}

/** `ensure_coding_chat_session`'s cut: 60 bytes of UTF-8 (Rust's `str::len`). */
const CODING_TITLE_BYTES = 60
const utf8 = new TextEncoder()

/**
 * a2a_dispatch.rs `ensure_coding_chat_session`: a session's title from its first message, trimmed, and past 60 UTF-8
 * bytes cut on a character boundary at or below 60, with "…".
 */
export const codingTitle = (message: string) => {
  const t = message.trim()
  if (utf8.encode(t).length <= CODING_TITLE_BYTES) return t
  let bytes = 0
  let cut = ''
  for (const ch of t) {
    bytes += utf8.encode(ch).length
    if (bytes > CODING_TITLE_BYTES) break
    cut += ch
  }
  return `${cut}…`
}

/** coding/events.rs `ToolStatus` as the reply's saved tool calls record it (`CodingAgentToolCallStatus`). */
const SAVED_TOOL_STATUS: Record<string, string> = {
  pending: 'pending',
  awaiting_approval: 'pending',
  approved: 'running',
  in_progress: 'running',
  completed: 'succeeded',
  failed: 'failed',
  rejected: 'denied',
  expired: 'timed_out',
  canceled: 'cancelled',
}

/**
 * A coding turn's tool calls as its saved reply carries them (coding/turn.rs `reply_metadata`): metadata only, no
 * arguments or output, each call folded from its `tool` events by `tool_id`, in the order first seen.
 */
type SavedToolCall = Record<string, unknown> & { id: string }
function foldToolEvent(calls: SavedToolCall[], d: Data) {
  if (d.event !== 'tool' || typeof d.tool_id !== 'string') return
  let call = calls.find((c) => c.id === d.tool_id)
  if (!call) {
    call = {
      id: d.tool_id,
      name: '',
      kind: 'other',
      status: 'unknown',
      association: 'exact',
      timestamp_quality: 'exact',
    }
    calls.push(call)
  }
  if (typeof d.title === 'string') call.name = d.title
  if (typeof d.tool_kind === 'string') call.kind = d.tool_kind
  if (typeof d.status === 'string') call.status = SAVED_TOOL_STATUS[d.status] ?? 'unknown'
  if (typeof d.started_at === 'string') call.started_at = d.started_at
  if (typeof d.ended_at === 'string') call.ended_at = d.ended_at
  if (typeof call.started_at === 'string' && typeof call.ended_at === 'string')
    call.duration_ms = Math.max(0, Date.parse(call.ended_at) - Date.parse(call.started_at))
}

/**
 * A turn's subagents as its saved reply keeps them (coding/subagents.rs `KeptSubagent`): each `subagent` event's facts,
 * the whole state each time but the task and report, which are kept until they change; its calls by their ACP ids; and,
 * for one the turn's own session started, `reply_offset`, where in the reply it came.
 */
type SavedSubagent = Record<string, unknown> & { id: string; tool_calls: SavedToolCall[] }
const SUBAGENT_STATE = [
  'parent_id',
  'parent_tool_id',
  'title',
  'role',
  'model',
  'state',
  'stop_reason',
  'started_at',
  'ended_at',
] as const
function foldSubagentEvent(subs: SavedSubagent[], d: Data, replyAt: number) {
  if (d.event === 'subagent' && typeof d.id === 'string') {
    let sub = subs.find((x) => x.id === d.id)
    if (!sub) {
      sub = { id: d.id, tool_calls: [], tool_call_count: 0 }
      if (d.parent_id == null) sub.reply_offset = replyAt
      subs.push(sub)
    }
    for (const key of SUBAGENT_STATE)
      if (d[key] !== undefined) sub[key] = d[key]
      else delete sub[key]
    if (typeof d.prompt === 'string') sub.prompt = d.prompt
    if (typeof d.report === 'string') sub.report = d.report
    if (typeof d.tool_calls === 'number') sub.tool_call_count = d.tool_calls
    return
  }
  const sub = typeof d.subagent === 'string' ? subs.find((x) => x.id === d.subagent) : undefined
  if (sub && typeof d.tool_id === 'string')
    foldToolEvent(sub.tool_calls, { ...d, tool_id: d.tool_id.slice(sub.id.length + 1) })
}

/**
 * A turn's background commands as its saved reply keeps them (`coding_agent.tasks[]`): each `task` event's fields, the
 * whole state each time.
 */
type SavedTask = Record<string, unknown> & { id: string }
const TASK_STATE = [
  'kind',
  'name',
  'description',
  'state',
  'tool_call_id',
  'parent_id',
  'started_at',
  'ended_at',
] as const
function foldTaskEvent(tasks: SavedTask[], d: Data) {
  if (d.event !== 'task' || typeof d.id !== 'string') return
  let task = tasks.find((x) => x.id === d.id)
  if (!task) {
    task = { id: d.id }
    tasks.push(task)
  }
  for (const key of TASK_STATE) if (d[key] !== undefined) task[key] = d[key]
}

/** `GET /api/sessions/{id}`'s `background.tasks[]`: each kept command, its fields or null. */
const sessionTaskRows = (tasks: readonly SavedTask[]) =>
  tasks.map((x) => {
    const text = (key: (typeof TASK_STATE)[number]) => (typeof x[key] === 'string' ? x[key] : null)
    return {
      id: x.id,
      kind: text('kind'),
      name: text('name'),
      description: text('description'),
      state: text('state'),
      tool_call_id: text('tool_call_id'),
      parent_id: text('parent_id'),
      started_at: text('started_at'),
      ended_at: text('ended_at'),
    }
  })

/**
 * A saved coding reply's `metadata`: its tool calls under `coding_agent`, or none when it made none; with subagents,
 * them too, and where each of the turn's own calls came in the reply (`reply_offsets`). The mock keeps those places
 * only for a turn with subagents, so the other scenarios' replies read back as they always have. Background commands,
 * when the turn left any, as `tasks`.
 */
const codingReplyMetadata = (
  calls: readonly SavedToolCall[],
  subs: readonly SavedSubagent[] = [],
  offsets: Readonly<Record<string, number>> = {},
  tasks: readonly SavedTask[] = [],
) =>
  calls.length || subs.length || tasks.length
    ? {
        coding_agent: {
          capture_policy: 'metadata_only',
          tool_calls: calls.map((c) => ({ ...c, name: c.name || String(c.kind) })),
          ...(subs.length
            ? {
                reply_offsets: offsets,
                subagents: subs.map((x) => ({
                  ...x,
                  tool_calls: x.tool_calls.map((c) => ({ ...c, name: c.name || String(c.kind) })),
                })),
              }
            : {}),
          ...(tasks.length ? { tasks: tasks.map((x) => ({ ...x })) } : {}),
        },
      }
    : null

/** coding/sse.rs `working_sse_tagged`'s `metadata.kind`, if the frame has one. */
const frameKind = (f: MockFrame) =>
  (f.data as { statusUpdate?: { metadata?: { kind?: string } } } | undefined)?.statusUpdate
    ?.metadata?.kind

/** sessions/admission.rs `SessionRefusal::sessions_disabled`. */
const SESSIONS_OFF = 'coding sessions are not enabled on this server'

/** The display form `tool_call.agent` carries (tool.rs:80-86 then react_loop.rs:817-820). */
const displayName = (name: string) => name.replace(/[-_ ./]/g, '-')

/** Swap the scenario placeholders for real agents and a fresh trace id. */
function routedFrames(
  ctx: ChatMockContext,
  frames: readonly MockFrame[],
  traceId: string,
): MockFrame[] {
  const running = ctx.agents().filter((a) => a.running)
  const a1 = displayName(running[0]?.name ?? 'agent')
  const a2 = displayName(running[1]?.name ?? running[0]?.name ?? 'agent')
  return frames.map((f) =>
    f.data === undefined
      ? f
      : {
          ...f,
          data: JSON.parse(
            JSON.stringify(f.data)
              .replaceAll(AGENT_1, a1)
              .replaceAll(AGENT_2, a2)
              .replaceAll(ROUTED_TRACE, traceId),
          ) as unknown,
        },
  )
}

const newTrace = () => `5eedf${String(++counter).padStart(27, '0')}`

type Data = Record<string, unknown>
const dataParts = (f: MockFrame): Data[] => {
  const parts =
    (
      f.data as
        { statusUpdate?: { status?: { message?: { parts?: { data?: Data }[] } } } } | undefined
    )?.statusUpdate?.status?.message?.parts ?? []
  return parts.flatMap((p) => (p.data ? [p.data] : []))
}

/**
 * `flow_steps` for a routed turn (a2a_dispatch.rs:681-715): one row per call with
 * `step_order = turn`; a `tool_result` overwrites every row of its turn (G-1); relayed calls sit
 * at depth 2 under the relaying agent; a pause adds an `awaiting_human` row.
 */
function flowSteps(frames: readonly MockFrame[]): FlowStep[] {
  const steps: FlowStep[] = []
  for (const d of frames.flatMap(dataParts)) {
    const turn = Number(d.turn ?? 0)
    const via = typeof d.via_agent === 'string' ? d.via_agent : null
    if (d.type === 'tool_call')
      steps.push({
        step_order: turn,
        depth: via ? 2 : 1,
        agent_name: String(d.agent),
        caller_agent_name: via ?? 'orchestrator',
        status: 'running',
      })
    if (d.type === 'tool_result')
      for (const st of steps)
        if (st.step_order === turn && st.depth === (via ? 2 : 1))
          st.status = d.success === false ? 'failed' : 'completed'
    // The server marks the agent's newest running call as paused; it adds no row (a2a_dispatch.rs, cb3aaf0c).
    if (d.type === 'awaiting_human') {
      const open = steps
        .filter(
          (st) => st.depth === 1 && st.agent_name === String(d.agent) && st.status === 'running',
        )
        .at(-1)
      if (open) open.status = 'awaiting_human'
    }
  }
  return steps
}

/** Read-only view for other mock groups and tests. */
export const chatMockRows = (): ChatSessionRow[] => [...chats.values()].map((c) => c.row)
/** The rows as the chat list answers them, with their message counts. */
export const chatMockListRows = (): ChatSessionRow[] => [...chats.values()].map(listRow)

/**
 * What the agent proxy saves for a chat turn sent to an agent with a `contextId` (EE Weave, d6b216fc1: "the proxy
 * saves both sides of every turn"): the session it names, created and titled from the first prompt when it doesn't
 * exist yet, gets the user's message now; the returned callback saves the reply, exactly as streamed, when the stream
 * ends. Another user's session is left alone.
 */
export function chatMockProxyTurn(
  ctx: ChatMockContext,
  sessionId: string,
  agent: { id: string; name: string },
  prompt: string,
): (reply: string) => void {
  seed(ctx)
  let c = chats.get(sessionId)
  if (c && c.row.user_id !== ctx.userId()) return () => undefined
  if (!c) {
    const now = ctx.now()
    const title = prompt.trim() ? prompt.trim().replace(/\s+/g, ' ').slice(0, 60) : 'New chat'
    c = { row: row(ctx, sessionId, agent.id, agent.name, title, now, now), messages: [], hitl: [] }
    chats.set(sessionId, c)
  }
  const chat = c
  chat.messages.push(msg(sessionId, 'user', prompt, ctx.now()))
  return (reply) => {
    if (!reply.trim()) return
    chat.messages.push(msg(sessionId, 'assistant', reply, ctx.now()))
    chat.row = { ...chat.row, updated_at: iso(ctx.now()) }
  }
}

/** A seeded coding session's chat (`chatMockOpenCodingSession`'s `earlier`). */
export interface CodingChatSeed {
  title: string
  at: number
  runtimeState: string
  turns: {
    user: string
    /** Absent: nothing was saved for the turn (a failed turn on a server that saved none). */
    reply?: string
    /**
     * The turn failed: its error, saved on its reply as `coding_agent.turn_error` (coding/turn.rs), on an assistant row
     * with no text when `reply` is ''.
     */
    turnError?: string
    at: number
    /** The turn's tool calls, saved on its reply (coding/turn.rs `reply_metadata`), timed from `at`. */
    toolCalls?: {
      id: string
      name: string
      kind: string
      status: string
      afterMs: number
      ms: number
    }[]
  }[]
}

/**
 * The chat row `POST /api/sessions` writes (sessions/model.rs `SessionStore::create`): titled "Coding session", on the
 * user's harness agent, with no `agent_url`; the list adds the agent's `harness` and the session's `runtime_state`
 * (chat/routes.rs `SESSION_LIST_SELECT`), which the coding-sessions mock keeps in step through `setRuntimeState`.
 */
export function chatMockOpenCodingSession(
  ctx: ChatMockContext,
  session: {
    sessionId: string
    agent: { id: string; name: string }
    harness: string
    /** A seeded session's past (`seedCodingSession`): its title, when it opened, its sandbox now and its turns. */
    earlier?: CodingChatSeed
  },
): { setRuntimeState(state: string): void; title(): string | null; remove(): void } {
  seed(ctx)
  const { earlier } = session
  const at = earlier?.at ?? ctx.now()
  const messages = (earlier?.turns ?? []).flatMap((t) => {
    const user = msg(session.sessionId, 'user', t.user, t.at)
    if (t.reply === undefined) return [user]
    const calls = codingReplyMetadata(
      (t.toolCalls ?? []).map(({ afterMs, ms, ...c }) => ({
        ...c,
        started_at: iso(t.at + afterMs),
        ended_at: iso(t.at + afterMs + ms),
        duration_ms: ms,
        association: 'exact',
        timestamp_quality: 'exact',
      })),
    )
    const metadata = t.turnError
      ? {
          coding_agent: {
            ...(calls?.coding_agent ?? { capture_policy: 'metadata_only', tool_calls: [] }),
            turn_error: { message: t.turnError },
          },
        }
      : calls
    return [user, { ...msg(session.sessionId, 'assistant', t.reply, t.at + 60_000), metadata }]
  })
  const chat: StoredChat = {
    row: {
      ...row(
        ctx,
        session.sessionId,
        session.agent.id,
        session.agent.name,
        earlier?.title ?? CODING_SESSION_TITLE,
        at,
        Date.parse(messages.at(-1)?.timestamp ?? '') || at,
      ),
      agent_url: null,
      harness: session.harness,
      runtime_state: earlier?.runtimeState ?? 'starting',
    },
    messages,
    hitl: [],
  }
  chats.set(session.sessionId, chat)
  return {
    setRuntimeState: (state) => {
      chat.row = { ...chat.row, runtime_state: state }
    },
    // The chat's title as the list has it now (the first message renames it), as the session list joins it in
    // (sessions/model.rs `list_for_user`: `s.title`); null once the chat is gone.
    title: () => chats.get(session.sessionId)?.row.title ?? null,
    remove: () => {
      chats.delete(session.sessionId)
    },
  }
}

const iso = (ms: number) => new Date(ms).toISOString()
/**
 * The file parts of a multipart body, by hand: Node's `Request.formData()` rejects the bodies
 * jsdom produces (the deploy mock's `readMultipart` exists for the same reason). Every file is
 * sent under the one field name `files`, so this keeps a list, not a map, and reads only what the
 * mock stores — name, type and length.
 */
async function readUploadedFiles(
  request: Request,
): Promise<{ name: string; type: string; size: number }[]> {
  const boundary = /boundary=([^;]+)/
    .exec(request.headers.get('content-type') ?? '')?.[1]
    ?.replace(/^"|"$/g, '')
  if (!boundary) return []
  const body = new Uint8Array(await request.arrayBuffer())
  const dec = new TextDecoder()
  const marker = new TextEncoder().encode(`--${boundary}`)
  const find = (from: number) => {
    outer: for (let i = from; i <= body.length - marker.length; i++) {
      for (let j = 0; j < marker.length; j++) if (body[i + j] !== marker[j]) continue outer
      return i
    }
    return -1
  }
  const out: { name: string; type: string; size: number }[] = []
  let at = find(0)
  while (at >= 0) {
    const start = at + marker.length
    if (body[start] === 45 && body[start + 1] === 45) break // `--` ends the body
    const next = find(start)
    if (next < 0) break
    const part = body.subarray(start + 2, next - 2)
    let headerEnd = -1
    for (let i = 0; i < part.length - 3; i++)
      if (part[i] === 13 && part[i + 1] === 10 && part[i + 2] === 13 && part[i + 3] === 10) {
        headerEnd = i
        break
      }
    if (headerEnd >= 0) {
      const headers = dec.decode(part.subarray(0, headerEnd))
      const filename = /filename="([^"]*)"/.exec(headers)?.[1]
      if (filename !== undefined)
        out.push({
          name: filename,
          type: /content-type:\s*([^\r\n]+)/i.exec(headers)?.[1]?.trim() ?? '',
          size: part.length - headerEnd - 4,
        })
    }
    at = next
  }
  return out
}

/** The upload route's own limits (`chat/routes.rs`). */
const MAX_FILES_PER_UPLOAD = 10
const MIB = 1024 * 1024
const TEXT_EXTENSIONS = ['.txt', '.md', '.csv', '.json', '.xml', '.yaml', '.yml', '.html']

function uploadLimit(f: { name: string; type: string }): { bytes: number; label: string } {
  if (f.type.startsWith('image/')) return { bytes: 25 * MIB, label: 'image' }
  if (f.type === 'application/pdf') return { bytes: 25 * MIB, label: 'PDF' }
  const textLike =
    f.type.startsWith('text/') ||
    ['application/json', 'application/xml', 'application/x-yaml', 'application/yaml'].includes(
      f.type,
    ) ||
    TEXT_EXTENSIONS.some((ext) => f.name.toLowerCase().endsWith(ext))
  if (textLike) return { bytes: MIB, label: 'text' }
  return { bytes: 10 * MIB, label: 'other' }
}

const id = (prefix: string) =>
  `5eedc${prefix}-0000-4000-8000-${String(++counter).padStart(12, '0')}`
const text = (body: string, s: number) =>
  new HttpResponse(body, { status: s, headers: { 'Content-Type': 'text/plain' } })
const unauthorized = () =>
  HttpResponse.json(
    { data: null, status_code: 401, message: 'missing or invalid token' },
    { status: 401 },
  )
const rpcError = (s: number, code: number, message: string) =>
  HttpResponse.json({ jsonrpc: '2.0', id: null, error: { code, message } }, { status: s })

/** Seed the chats now (other mocks read them, e.g. the optimization preview's latest chat). */
export const ensureChatSeed = (ctx: ChatMockContext) => seed(ctx)

function seed(ctx: ChatMockContext) {
  if (seeded) return
  seeded = true
  // A workspace fresh from setup (`try-run`, mocks/tryRun.ts) has had no chats yet.
  if (ctx.hasVariant?.('try-run')) return
  ctx.seedCoding?.()
  const now = ctx.now()
  const running = ctx.agents().filter((a) => a.running)
  const a = running[0]
  if (!a) return
  const sid = '5eedc000-0000-4000-8000-00000000c001'
  const t0 = now - 3 * 3_600_000
  chats.set(sid, {
    row: row(ctx, sid, a.id, a.name, 'Summarise last week’s incidents', t0, t0 + 60_000),
    messages: [
      msg(sid, 'user', 'Summarise last week’s incidents', t0),
      {
        ...msg(
          sid,
          'assistant',
          '**Three incidents** last week:\n\n1. Login latency spike (resolved)\n2. Queue backlog on Tuesday\n3. One failed deploy, rolled back\n\n```bash\nnasiko logs weather --since 7d\n```',
          t0 + 60_000,
        ),
        input_tokens: 812,
        output_tokens: 96,
        model: 'gpt-4o-mini',
        duration_ms: 1240,
        cost_usd: '0.00210000',
        usage_estimated: false,
        trace_id: ctx.traceId?.() || SCENARIO_TRACE,
      },
    ],
    hitl: [],
  })
  // A chat whose newest user row never got a reply (the lost-reply path, plan §6.7).
  const lost = '5eedc000-0000-4000-8000-00000000c002'
  const t1 = now - 26 * 3_600_000
  chats.set(lost, {
    row: row(ctx, lost, a.id, a.name, 'Check the nightly export', t1, t1),
    messages: [msg(lost, 'user', 'Check the nightly export', t1)],
    hitl: [],
  })
  // A routed chat (v1 shows it read-only).
  const routed = '5eedc000-0000-4000-8000-00000000c003'
  const t2 = now - 50 * 3_600_000
  chats.set(routed, {
    row: {
      ...row(ctx, routed, null, null, 'Which agent handles invoices?', t2, t2 + 30_000),
      agent_url: '/api/orchestrator/a2a',
    },
    messages: [
      msg(routed, 'user', 'Which agent handles invoices?', t2),
      msg(routed, 'assistant', 'The **finance** agent handles invoices.', t2 + 30_000),
    ],
    hitl: [],
  })
  seedRecorded(ctx, now)
  // v1c M2: the observability mock's showcase session is also one of the viewer's chats, so Sessions and the
  // trace page have a chat to open (a Sessions row id is a chat id, §2.4). Other seeded sessions have none.
  const t3 = now - 6 * 86_400_000
  chats.set(SHOWCASE_SESSION, {
    row: row(ctx, SHOWCASE_SESSION, a.id, a.name, 'Review PR #481', t3, t3 + 90_000),
    messages: [
      msg(SHOWCASE_SESSION, 'user', 'Review PR #481', t3),
      msg(
        SHOWCASE_SESSION,
        'assistant',
        "Couldn't fetch the diff: github.get_diff kept failing and the last attempt timed out.",
        t3 + 90_000,
      ),
    ],
    hitl: [],
  })
  if (manyChats || ctx.hasVariant?.('many-chats')) seedManyChats(ctx, now, running)
  // Last, so c060 (many-chats) exists when its request is added.
  if (waiting || ctx.hasVariant?.('waiting')) seedWaiting(ctx, now, a)
}

/**
 * v1c P-5: a recorded harness chat (c004) and a metadata-only one (c005), older than c001-c003. The list
 * names a harness agent `<username>-<agent>` and marks it `is_coding_agent` (§2.2); stored messages are
 * written only under the `content` policy, so they always say it (§2.3).
 */
function seedRecorded(ctx: ChatMockContext, now: number) {
  const h = ctx.harness?.() ?? null
  const user = ctx.username?.() ?? 'admin'
  const agentName = `${user}-${h?.name ?? 'claude-code'}`
  const recorded = (sid: string, title: string, at: number): ChatSessionRow => ({
    ...row(ctx, sid, h?.id ?? null, agentName, title, at, at + 600_000),
    agent_url: h ? `/api/agents/${h.id}` : 'https://harness.local/claude-code',
    is_coding_agent: true,
  })
  const c4 = '5eedc000-0000-4000-8000-00000000c004'
  const t4 = now - 4 * 86_400_000
  // Usage as the CLI reports it (estimated, API list price: claude-sonnet-4 at $3 / $15 per M tokens), plus the
  // ledger's proposed per-turn records (AH-7, plans/feat-agent-centric.md PR1b): context report, memory use and the
  // controls that acted. The ledger reads those only in preview mode.
  const turn = (
    i: number,
    prompt: string,
    reply: string,
    calls: ToolCallSeed[],
    proposed: Record<string, unknown> = {},
  ) => {
    const at = t4 + i * 120_000
    const input = 12_000 + i * 3_000
    const output = 900 + i * 200
    return [
      { ...msg(c4, 'user', prompt, at), external_turn_id: `c004-turn-${i}` },
      {
        ...msg(c4, 'assistant', reply, at + 60_000),
        external_turn_id: `c004-turn-${i}`,
        model: 'claude-sonnet-4',
        input_tokens: input,
        output_tokens: output,
        cost_usd: ((input * 3 + output * 15) / 1e6).toFixed(6),
        usage_estimated: true,
        metadata: {
          coding_agent: {
            capture_policy: 'content',
            tool_calls: calls.map((c, n) => toolCall(c, at + n * 4_000)),
            ...proposed,
          },
        },
      },
    ]
  }
  const ctxReport = (pool: number, poolTokens: number, kept: number, keptTokens: number) => ({
    'nasiko.context.strategy': 'pacms',
    'nasiko.context.level': 'medium',
    'nasiko.context.pool': pool,
    'nasiko.context.pool_tokens': poolTokens,
    'nasiko.context.kept': kept,
    'nasiko.context.kept_tokens_est': keptTokens,
  })
  const control = (
    i: number,
    kind: string,
    rule: { id: string; name: string },
    outcome: string,
    extra: Record<string, unknown> = {},
  ) => ({ at: iso(t4 + i * 120_000 + 30_000), kind, rule, outcome, ...extra })
  chats.set(c4, {
    row: recorded(c4, 'Refactor billing webhook', t4),
    messages: [
      // Six calls, one failed: the summary chip reads "6 tool calls · 1 failed" (§7 test 12).
      ...turn(
        0,
        'Refactor the billing webhook handler and run the tests.',
        'I split the handler into validation, routing and response building. One test fails on an external timeout.',
        [
          {
            name: 'read_file',
            status: 'succeeded',
            args: { path: 'src/billing/webhook.ts' },
            out: { lines: 214 },
            ms: 40,
          },
          {
            name: 'grep',
            status: 'succeeded',
            args: { pattern: 'retryCount' },
            out: { matches: 3 },
            ms: 25,
            association: 'turn',
          },
          {
            name: 'edit_file',
            status: 'succeeded',
            args: { path: 'src/billing/webhook.ts' },
            out: { changed: 3 },
            ms: 120,
          },
          {
            name: 'write_file',
            status: 'succeeded',
            args: { path: 'src/billing/validate.ts' },
            out: '',
            ms: 30,
          },
          {
            name: 'run_tests',
            status: 'failed',
            args: { cmd: 'npm test -- billing' },
            error: 'Timeout: stripe-mock did not answer in 5000 ms',
            ms: 4100,
          },
          {
            name: 'glob',
            status: 'succeeded',
            args: { pattern: 'src/billing/*.ts' },
            out: ['webhook.ts', 'validate.ts'],
            ms: 5,
          },
        ],
        {
          context: ctxReport(40, 21_400, 12, 12_000),
          memory: { tokens: 1_800, items: 4 },
          controls: [
            control(
              0,
              'context',
              { id: 'pacms-medium', name: 'History: PACMS (Medium)' },
              'trimmed',
              { tokens_saved: 9_400 },
            ),
          ],
        },
      ),
      // Five calls (shown one by one): the other failure statuses and the calls with no result.
      ...turn(
        1,
        'Why did the test time out?',
        'Still checking the mock server.',
        [
          {
            name: 'bash',
            status: 'denied',
            args: { cmd: 'rm -rf node_modules' },
            error: 'The user denied this command.',
          },
          {
            name: 'web_fetch',
            status: 'timed_out',
            args: { url: 'https://status.stripe.com' },
            ms: 30_000,
          },
          { name: 'grep', status: 'cancelled', args: { pattern: 'stripe-mock' } },
          { name: 'bash', status: 'pending', args: { cmd: 'docker ps' }, quality: 'inferred' },
          {
            name: 'read_file',
            status: 'running',
            args: { path: 'docker-compose.yml' },
            quality: 'receipt',
          },
        ],
        {
          context: ctxReport(42, 24_100, 14, 15_000),
          memory: { tokens: 2_100, items: 5 },
          controls: [
            control(
              1,
              'tool_rule',
              { id: 'rule-shell-delete', name: 'Block destructive shell commands' },
              'blocked',
              { tool: 'bash' },
            ),
          ],
        },
      ),
      ...turn(
        2,
        'Summarise the diff.',
        'Three functions extracted; behavior unchanged except clearer 4xx errors.',
        [
          // A value the CLI already cut (CLI integration/report.rs canonical_event, cb3aaf0c): a string where JSON was expected, longer than the UI cap.
          {
            name: 'git_diff',
            status: 'succeeded',
            args: { staged: true },
            out: `{"diff":"${'+ extracted line\\n'.repeat(200)}… [truncated by nasiko CLI: 1048576 bytes]`,
            ms: 60,
          },
          { name: 'telemetry', status: 'unknown', association: 'unknown' },
          // Two subagents (R15, mocks/subagents.ts): each call's id is its child session's spawn_tool_call_id.
          {
            id: SPAWN_CALLS.explore,
            name: 'Task',
            status: 'succeeded',
            args: { subagent_type: 'Explore', description: 'Find every caller of the webhook' },
            ms: 95_000,
          },
          {
            id: SPAWN_CALLS.review,
            name: 'Task',
            status: 'succeeded',
            args: {
              subagent_type: 'general-purpose',
              description: 'Review the extracted functions',
            },
            ms: 48_000,
          },
        ],
        {
          context: ctxReport(44, 27_300, 15, 18_000),
          controls: [
            control(2, 'budget', { id: 'owner-budget', name: 'Your monthly budget' }, 'warned'),
          ],
        },
      ),
    ],
    hitl: [],
  })
  const c5 = '5eedc000-0000-4000-8000-00000000c005'
  chats.set(c5, {
    // 10 days back: Older in the rail, and off the demo's spike day now that session/list lists recorded chats too
    // (docs/designs/openruntime-demo-script.md pins that day's session count).
    row: recorded(c5, CODING_SESSION_TITLE, now - 10 * 86_400_000),
    messages: [],
    hitl: [],
  })
  // 60 recorded sessions in the last hour (c101-c160): newer than every live chat, so the rail's first page is
  // all recorded, and Chats shows "No live chats in the loaded list" until Load more (DS12).
  if (manyRecorded || ctx.hasVariant?.('many-recorded')) {
    for (let n = 101; n <= 160; n++) {
      const sid = `5eedc000-0000-4000-8000-00000000c${n}`
      const at = now - (n - 100) * 60_000 - 600_000
      chats.set(sid, {
        row: recorded(sid, `Harness session ${n - 100}`, at),
        messages: [
          msg(sid, 'user', 'Run the linter', at),
          msg(sid, 'assistant', 'Lint is clean.', at + 60_000),
        ],
        hitl: [],
      })
    }
  }
}

/**
 * v1c §5.11 Waiting seeds, opt-in so c001-c005 and existing tests stay as they are. They cover each way a
 * pending request finds its chat (§5.9): c006 an orchestrator request (`chat_session_id` set); c007 a
 * direct_chat request with `context_id` only, plus an `mcp_tool` request with `chat_session_id: null` that
 * only c007's history `hitl[]` places; c008 two requests on one chat. Outside any chat: a `maf` step, and a
 * request on someone else's chat, returned only to a superuser (router/hitl.rs list_pending, cb3aaf0c). Under many-chats, c060
 * (rail page 2) also waits.
 */
function seedWaiting(ctx: ChatMockContext, now: number, a: { id: string; name: string }) {
  const ask = (message: string) => ({
    message,
    options: [{ label: 'Yes' }, { label: 'No' }],
    allow_custom_input: true,
  })
  const at = (h: number) => now - h * 3_600_000
  const c6 = '5eedc000-0000-4000-8000-00000000c006'
  chats.set(c6, {
    row: { ...row(ctx, c6, null, null, 'Plan the Q3 migration', at(2), at(2)), agent_url: null },
    messages: [msg(c6, 'user', 'Plan the Q3 migration', at(2))],
    hitl: [
      {
        ...hitlRow(
          c6,
          a.id,
          'input_required',
          ask('Migrate the **billing** tables first?'),
          at(2),
          undefined,
          'orchestrator',
        ),
      },
    ],
  })
  const c7 = '5eedc000-0000-4000-8000-00000000c007'
  // Tool approvals name their tool, as the server's do (`question.tool_name`, hitl notifier / dispatcher tests, cb3aaf0c).
  const direct7 = hitlRow(
    c7,
    a.id,
    'tool_approval',
    { ...ask('Allow the agent to run `rm -rf build`?'), tool_name: 'bash' },
    at(5),
  )
  const mcp7: HitlDto = {
    ...hitlRow(
      c7,
      a.id,
      'tool_approval',
      {
        ...ask('Allow the MCP tool <b>github.merge</b>?'),
        tool_name: 'github.merge',
        connector_id: 'github',
      },
      at(4),
    ),
    execution: {
      origin: 'mcp_tool',
      agent_id: a.id,
      task_id: null,
      context_id: null,
      chat_session_id: null,
      maf_execution_id: null,
      maf_step_index: null,
    },
  }
  chats.set(c7, {
    row: row(ctx, c7, a.id, a.name, 'Clean the build folder', at(5), at(4)),
    messages: [msg(c7, 'user', 'Clean the build folder', at(5))],
    hitl: [direct7, mcp7],
  })
  const c8 = '5eedc000-0000-4000-8000-00000000c008'
  const two = (h: number, q: string) => ({
    ...hitlRow(c8, a.id, 'input_required', ask(q), at(h)),
    execution: {
      origin: 'direct_chat',
      agent_id: a.id,
      task_id: 'task-5eed',
      context_id: c8,
      chat_session_id: c8,
      maf_execution_id: null,
      maf_step_index: null,
    },
  })
  chats.set(c8, {
    row: row(ctx, c8, a.id, a.name, 'Rotate the API keys', at(8), at(7)),
    messages: [msg(c8, 'user', 'Rotate the API keys', at(8))],
    hitl: [two(8, 'Rotate the staging key too?'), two(7, 'Notify the on-call channel?')],
  })
  const none = {
    task_id: null,
    context_id: null,
    chat_session_id: null,
    maf_execution_id: null,
    maf_step_index: null,
  }
  standalonePending = [
    {
      row: {
        ...hitlRow(
          'none',
          a.id,
          'input_required',
          ask('Approve the nightly workflow step?'),
          at(10),
        ),
        execution: {
          origin: 'maf',
          agent_id: a.id,
          ...none,
          maf_execution_id: 'maf-1',
          maf_step_index: 2,
        },
      },
      othersOnly: false,
    },
    {
      row: {
        ...hitlRow(
          '5eedc000-0000-4000-8000-00000000c099',
          a.id,
          'input_required',
          ask("Someone else's question"),
          at(1),
          undefined,
          'orchestrator',
        ),
      },
      othersOnly: true,
    },
  ]
  const c60 = chats.get('5eedc000-0000-4000-8000-00000000c060')
  if (c60)
    c60.hitl.push({
      ...hitlRow(
        c60.row.session_id,
        a.id,
        'input_required',
        ask('Ship the old export too?'),
        at(30),
      ),
      execution: {
        origin: 'direct_chat',
        agent_id: a.id,
        task_id: 'task-5eed',
        context_id: c60.row.session_id,
        chat_session_id: c60.row.session_id,
        maf_execution_id: null,
        maf_step_index: null,
      },
    })
}

interface ToolCallSeed {
  name: string
  status: string
  args?: unknown
  out?: unknown
  error?: string
  ms?: number
  association?: 'exact' | 'turn' | 'unknown'
  quality?: 'exact' | 'inferred' | 'receipt' | 'unknown'
  /** A fixed id, for a call something else names (a subagent's `spawn_tool_call_id`); generated otherwise. */
  id?: string
}

/** A stored tool call (`types/src/coding_agent.rs` ToolCall, cb3aaf0c): Option fields left out when absent. */
function toolCall(c: ToolCallSeed, at: number): Record<string, unknown> {
  const quality = c.quality ?? 'exact'
  return {
    // A fixed id takes no number from the counter, so every generated id stays as it was.
    id: c.id ?? id('t'),
    name: c.name,
    kind: c.name === 'bash' ? 'shell' : 'tool',
    status: c.status,
    ...(c.args !== undefined ? { arguments: c.args } : {}),
    ...(c.out !== undefined ? { output: c.out } : {}),
    ...(c.error !== undefined ? { error: c.error } : {}),
    ...(quality === 'exact'
      ? {
          started_at: iso(at),
          ...(c.ms !== undefined ? { ended_at: iso(at + c.ms), duration_ms: c.ms } : {}),
        }
      : { started_at: iso(at) }),
    association: c.association ?? 'exact',
    timestamp_quality: quality,
  }
}

/** v1c P-5: 55 more rows (c011-c065, 60 in all), spread over every date group, so Load more pages (limit 50). */
function seedManyChats(ctx: ChatMockContext, now: number, running: { id: string; name: string }[]) {
  const titles = [
    'Draft release notes',
    'Check the nightly export',
    'Triage billing issue',
    'Review PR',
    'Summarise support tickets',
    'Plan the migration',
    'Find auth docs',
    'Weekly metrics',
  ]
  for (let i = 0; i < 55; i++) {
    const n = 11 + i
    const sid = `5eedc000-0000-4000-8000-00000000c${String(n).padStart(3, '0')}`
    // From 20 minutes ago to about 6 weeks back, so Today, Yesterday, Previous 7 days and Older all fill.
    const at = now - (20 * 60_000 + i * i * 1_300_000)
    const a = running[i % Math.max(1, running.length)]
    const routedRow = i % 5 === 0 || !a
    const r = routedRow
      ? {
          ...row(ctx, sid, null, null, `${titles[i % titles.length]} ${n}`, at, at),
          agent_url: null,
        }
      : row(ctx, sid, a.id, a.name, `${titles[i % titles.length]} ${n}`, at, at)
    chats.set(sid, {
      row: r,
      messages: [
        msg(sid, 'user', r.title, at),
        msg(sid, 'assistant', `Done: ${r.title.toLowerCase()}.`, at),
      ],
      hitl: [],
    })
  }
}

/** `SessionData` (create): no updated_at, user_id, agent_name or rollups (routes.rs session_response; live 2026-09-27). */
function sessionData(r: ChatSessionRow) {
  return {
    session_id: r.session_id,
    created_at: r.created_at,
    title: r.title,
    agent_id: r.agent_id,
    agent_url: r.agent_url,
  }
}

/** `ChatSession` (PUT): the stored row, without the list view's agent_name, is_coding_agent or rollups (models.rs:15-23). */
function chatSession(r: ChatSessionRow) {
  return {
    session_id: r.session_id,
    user_id: r.user_id,
    agent_id: r.agent_id,
    agent_url: r.agent_url,
    title: r.title,
    created_at: r.created_at,
    updated_at: r.updated_at,
  }
}

function row(
  ctx: ChatMockContext,
  sessionId: string,
  agentId: string | null,
  agentName: string | null,
  title: string,
  created: number,
  updated: number,
): ChatSessionRow {
  return {
    session_id: sessionId,
    user_id: ctx.userId(),
    agent_id: agentId,
    agent_url: agentId ? `/api/agents/${agentId}` : null,
    title,
    created_at: iso(created),
    updated_at: iso(updated),
    agent_name: agentName,
    is_coding_agent: false,
    // `ChatSessionView` (chat/models.rs): set only on a coding session's row (`chatMockOpenCodingSession`).
    harness: null,
    runtime_state: null,
    last_message: null,
    message_count: 0,
    trace_count: 0,
    total_tokens: null,
    latency_p50_ms: null,
  }
}

function msg(
  sessionId: string,
  role: 'user' | 'assistant',
  content: string,
  at: number,
): ChatMessage {
  return {
    id: id('m'),
    session_id: sessionId,
    external_turn_id: null,
    role,
    content,
    file_parts: null,
    has_file_parts: false,
    timestamp: iso(at),
    input_tokens: null,
    output_tokens: null,
    cache_read_tokens: null,
    cache_creation_tokens: null,
    model: null,
    duration_ms: null,
    cost_usd: null,
    usage_estimated: null,
    trace_id: null,
    metadata: null,
  }
}

/** The routed assistant row the server writes at Done (a2a_dispatch.rs:946-971): no agent name, no metadata. */
function persistRouted(
  ctx: ChatMockContext,
  c: StoredChat,
  frames: readonly MockFrame[],
  traceId: string,
) {
  const reply = routedReplyOf(frames)
  if (!reply.trim()) return
  // The same usage the stream's usage_meta carried.
  const u = routedUsage
  c.messages.push({
    ...msg(c.row.session_id, 'assistant', reply, ctx.now()),
    trace_id: traceId,
    duration_ms: u.duration_ms,
    input_tokens: u.input_tokens,
    output_tokens: u.output_tokens,
    model: u.model,
    cost_usd: u.cost_usd.toFixed(8),
    usage_estimated: u.estimated,
  })
  c.row = { ...c.row, updated_at: iso(ctx.now()) }
}

function listRow(c: StoredChat): ChatSessionRow {
  const last = c.messages[c.messages.length - 1]
  return {
    ...c.row,
    last_message: last ? last.content.slice(0, 200) : null,
    message_count: c.messages.length,
    trace_count: c.messages.filter((m) => m.trace_id).length,
    total_tokens:
      c.messages.reduce((n, m) => n + (m.input_tokens ?? 0) + (m.output_tokens ?? 0), 0) || null,
  }
}

function hitlRow(
  sessionId: string,
  agentId: string,
  kind: HitlKind,
  question: HitlDto['question'],
  now: number,
  requestId?: string,
  origin: 'direct_chat' | 'orchestrator' = 'direct_chat',
): HitlDto {
  const actions: Record<HitlKind, string[]> = {
    input_required: ['answer', 'cancel'],
    auth_required: ['start', 'confirm', 'cancel'],
    tool_approval: ['approve', 'reject', 'cancel'],
  }
  return {
    id: requestId ?? id('h'),
    kind,
    status: 'pending',
    resume_status: 'not_started',
    question,
    human_response: null,
    // A routed pause is the orchestrator's: chat_session_id is the chat, task/context the sub-agent's (§2.7).
    execution:
      origin === 'orchestrator'
        ? {
            origin,
            agent_id: agentId,
            task_id: 'sub-task',
            context_id: 'sub-ctx',
            chat_session_id: sessionId,
            maf_execution_id: null,
            maf_step_index: null,
          }
        : // A direct pause carries the chat as chat_session_id too (agent_proxy.rs persist_direct_chat_pause callers, cb3aaf0c).
          {
            origin,
            agent_id: agentId,
            task_id: 'task-5eed',
            context_id: sessionId,
            chat_session_id: sessionId,
            maf_execution_id: null,
            maf_step_index: null,
          },
    // quirk: §10.5 — static per kind, not filtered by status (hitl.rs:256-262).
    allowed_actions: actions[kind],
    expires_at: iso(now + 7 * 86_400_000),
    created_at: iso(now),
    resolved_at: null,
  }
}

/**
 * `resolve_structured_answer` (router/hitl.rs:159-220): trim; single-select takes one offered
 * label (or custom text when allowed); multi-select takes an array of offered labels, deduped,
 * plus an optional custom answer. Returns the stored `human_response`, or the 400 message.
 */
function structuredAnswer(
  h: HitlDto,
  answer: unknown,
  custom: unknown,
): Record<string, unknown> | string {
  const labels = (h.question?.options ?? []).map((o) => o.label)
  const allowCustom = h.question?.allow_custom_input === true || !labels.length
  const customAnswer = typeof custom === 'string' && custom.trim() ? custom.trim() : undefined
  if (h.question?.multi_select !== true) {
    if (Array.isArray(answer)) return 'answer must be a single string for a single-select question'
    const a = typeof answer === 'string' ? answer.trim() : ''
    if (!a) return 'answer is required for input_required'
    if (!labels.includes(a) && !allowCustom)
      return 'answer does not match any offered option, and custom input is not allowed for this question'
    return { answer: a }
  }
  if (
    answer !== undefined &&
    !Array.isArray(answer) &&
    !(typeof answer === 'string' && !answer.trim())
  )
    return 'answer must be an array of selected options for a multi-select question'
  const picked: string[] = []
  for (const raw of Array.isArray(answer) ? answer : []) {
    const label = String(raw).trim()
    if (!labels.includes(label))
      return 'answer contains an option that was not offered by this question'
    if (!picked.includes(label)) picked.push(label)
  }
  if (!picked.length && !customAnswer)
    return 'at least one selected option or a custom answer is required'
  return customAnswer ? { answer: picked, custom_answer: customAnswer } : { answer: picked }
}

const HITL_SCENARIOS: Partial<Record<ChatScenario, true>> = { 'hitl-options': true }

/** The view `GET .../model` answers; `coding` is a chat with a coding harness, the only kind that takes an effort. */
function modelViewOf(
  agentId: string | null,
  coding: boolean,
  pick: ModelPick | undefined,
): ChatModelView {
  const offer: ChatModelOffer = modelOffer?.(agentId) ?? {
    decided_by: 'none',
    models: [],
    default: null,
  }
  const model = pick?.model ?? null
  return {
    ...offer,
    efforts: coding ? EFFORTS : [],
    pick: {
      model,
      effort: pick?.effort ?? null,
      model_available: model === null || offer.models.some((m) => m.model === model),
    },
  }
}

const modelRefusal = (status: number, code: string, error: string) =>
  HttpResponse.json({ error, code }, { status })

export function chatHandlers(ctx: ChatMockContext): HttpHandler[] {
  const guard = () => (ctx.loggedIn() ? null : unauthorized())
  const isCodingAgent = (agentId: string | null) =>
    agentId !== null && agentId === ctx.harness?.()?.id

  /** A routed dispatch: the orchestrator's stream, with the assistant row saved server-side at Done (§2.3). */
  const routedDispatch = (sessionId: string, message: string) => {
    const picked = fixedScenario ?? ctx.scenario()
    const scenario: ChatScenario = isRoutedScenario(picked) ? picked : 'routed-plain'
    // Pre-stream errors (a2a_dispatch.rs:2204-2242); 429 is plain text with no Retry-After.
    if (scenario === 'routed-400')
      return rpcError(400, -32602, 'invalid params: message has no parts')
    if (scenario === 'routed-429') return text(RATE_LIMIT_BODY, 429)
    if (scenario === 'routed-500') return rpcError(500, -32603, 'internal error')
    if (scenario === 'routed-503' || !ctx.agents().some((a) => a.running))
      return rpcError(503, -32603, 'no agents available')
    const c = chats.get(sessionId)
    const traceId = newTrace()
    let frames = routedFrames(ctx, CHAT_SCENARIOS[scenario], traceId)
    if (scenario.startsWith('routed-hitl') || scenario.startsWith('routed-reconnect')) {
      const running = ctx.agents().filter((a) => a.running)
      const hitlFrame = frames.find((f) => dataParts(f).some((d) => d.type === 'hitl'))
      const part = hitlFrame ? dataParts(hitlFrame).find((d) => d.type === 'hitl') : undefined
      if (c && part) {
        const req = hitlRow(
          sessionId,
          running[0]!.id,
          'input_required',
          (part.question as HitlDto['question']) ?? null,
          ctx.now(),
          id('h'),
          'orchestrator',
        )
        c.hitl.push(req)
        frames = frames.map((f) =>
          f === hitlFrame
            ? { data: status('TASK_STATE_WORKING', [{ data: { ...part, id: req.id } }]) }
            : f,
        )
      }
    }
    flows.set(traceId, flowSteps(frames))
    // a2a_dispatch.rs titles a routed flow with the user's message.
    flowMeta.set(traceId, { at: Date.now(), sessionId, title: message })
    return sseResponse(
      frames.map((f, i) => (i === 0 ? f : { ...f, delayMs: f.delayMs ?? 15 })),
      {
        failAtEnd: scenario === 'routed-cut',
        // Done only when the stream ran to the end: a client that disconnected early loses it (§2.3).
        onDone: () => {
          if (c) persistRouted(ctx, c, frames, traceId)
        },
      },
    )
  }
  const own = (sid: string) => {
    const c = chats.get(sid)
    return c && c.row.user_id === ctx.userId() ? c : null
  }
  /** The caller's coding chat a message to `agentId` (the harness agent's id, or its name `harness-<id>`) goes to. */
  const codingChat = (sessionId: string, agentId: string) => {
    const c = own(sessionId)
    return c?.row.harness && (c.row.agent_id === agentId || agentId === `harness-${c.row.harness}`)
      ? c
      : null
  }
  /**
   * A turn's background phase (sessions/background/phase.rs), on the server's clock: `CODING_BACKGROUND_PHASE` played
   * frame by frame to `tasks/resubscribe`'s readers (each frame's `seq` stamped as it goes out), each subagent's news
   * folded into the launching reply (`rewrite`) and the session's `background`, the root's own work saved as a cycle
   * message of its own (closed when a subagent goes idle, as the UI splits them, and at the end), and the terminal
   * frame with why it ended. Nobody reading changes nothing. It starts when its turn names it (early naming, before the
   * turn drains): readers can join at once, and get the latest frames again (`turnSubscribers` replay, seqs kept); it
   * plays once the turn has saved its reply (`launch`; null when the turn didn't answer, and the phase ends unplayed).
   * The requests it asks, and those its turn carried into it (`carried`), are its own: closed when it ends.
   */
  /** The answer `row` gets (its status once not pending); a turn cut short first closes it `canceled`. */
  const answered = (row: HitlDto, cancel: AbortSignal) =>
    new Promise<string>((resolve) => {
      const check = () => {
        if (row.status !== 'pending') return resolve(row.status)
        if (cancel.aborted) {
          row.status = 'canceled'
          row.resolved_at = iso(ctx.now())
          return resolve('canceled')
        }
        setTimeout(check, 100)
      }
      check()
    })
  /** One coding event (`event_sse`) on turn `taskId`'s stream, with its own `seq`. */
  const eventFrame = (
    taskId: string,
    sessionId: string,
    body: Record<string, unknown>,
    seq: number,
  ): MockFrame => ({
    data: {
      statusUpdate: {
        taskId,
        contextId: sessionId,
        status: {
          state: 'TASK_STATE_WORKING',
          message: {
            contextId: sessionId,
            taskId,
            role: 'ROLE_AGENT',
            parts: [
              {
                data: {
                  ...body,
                  schema_version: '1.0',
                  seq,
                  ts: iso(ctx.now()),
                  session_id: sessionId,
                  turn_id: taskId,
                },
              },
            ],
          },
          timestamp: iso(ctx.now()),
        },
        metadata: { kind: body.event },
      },
    },
    delayMs: 40,
  })
  /**
   * What a new turn takes up from the phase it took over (contract revision 2): each request the phase carried, asked
   * again on this turn's stream under the same id, with the same subagent and question (its facts, its call waiting,
   * the approval, the `hitl` frame); one answered in the gap, its answer delivered at once. Its frames' `seq`s come
   * first (`seqs` of them, room left for what follows each answer); `settled` is what follows an answer.
   */
  const takeCarried = (c: StoredChat, taskId: string) => {
    const sessionId = c.row.session_id
    const asked = new Set<string>()
    const frames: MockFrame[] = []
    /** Each request's own slice of seqs: its asking, then what follows its answer. */
    const base = new Map<string, number>()
    const SLOT = 10
    let next = 0
    const parts = (id: string) => {
      const ask = c.asks?.get(id)
      const approval = ask?.approval
      const subagent = typeof approval?.subagent === 'string' ? approval.subagent : undefined
      const facts = subagent ? c.subagentFacts?.get(subagent) : undefined
      const toolId = typeof approval?.tool_id === 'string' ? approval.tool_id : undefined
      const tool = toolId ? c.toolAsks?.get(toolId) : undefined
      return { ask, approval, facts, tool }
    }
    const settled = (id: string, answer: string): MockFrame[] => {
      const { approval, facts, tool } = parts(id)
      if (answer !== 'resolved' && answer !== 'rejected') return []
      const allowed = answer === 'resolved'
      let seq = (base.get(id) ?? 0) + 4
      const said = (body: Record<string, unknown> | undefined) =>
        body ? [eventFrame(taskId, sessionId, body, ++seq)] : []
      return [
        ...said(
          approval && {
            ...approval,
            status: allowed ? 'approved' : 'rejected',
            chosen: allowed ? 'allow' : 'reject',
          },
        ),
        ...said(facts && { ...facts, state: 'running' }),
        ...said(tool && { ...tool, status: allowed ? 'in_progress' : 'rejected' }),
        ...(allowed ? said(tool && { ...tool, status: 'completed' }) : []),
        ...said(
          facts && {
            ...facts,
            state: 'idle',
            stop_reason: 'end_turn',
            ended_at: iso(ctx.now()),
          },
        ),
      ]
    }
    for (const id of c.carried ?? []) {
      const row = c.hitl.find((h) => h.id === id)
      const { ask, approval, facts, tool } = parts(id)
      if (!row || !ask) continue
      base.set(id, next)
      next += SLOT
      c.carried?.delete(id)
      // Answered while no turn held it: the answer is delivered, nothing is asked again.
      if (row.status !== 'pending') {
        frames.push(...settled(id, row.status))
        continue
      }
      asked.add(id)
      let seq = base.get(id) ?? 0
      if (facts)
        frames.push(eventFrame(taskId, sessionId, { ...facts, state: 'requires_action' }, ++seq))
      if (tool) frames.push(eventFrame(taskId, sessionId, tool, ++seq))
      if (approval) frames.push(eventFrame(taskId, sessionId, approval, ++seq))
      frames.push({
        data: {
          statusUpdate: {
            taskId,
            contextId: sessionId,
            status: {
              state: 'TASK_STATE_INPUT_REQUIRED',
              message: {
                contextId: sessionId,
                taskId,
                role: 'ROLE_AGENT',
                parts: [
                  {
                    data: {
                      type: 'hitl',
                      id,
                      kind: 'tool_approval',
                      task_id: taskId,
                      context_id: sessionId,
                      question: ask.question,
                    },
                  },
                ],
              },
              timestamp: iso(ctx.now()),
            },
          },
        },
      })
    }
    return { frames, asked, seqs: next, settled }
  }
  const startBackground = ({
    c,
    launch,
    subagents,
    tasks,
    rewrite,
    ids,
    session,
    phase,
    carried,
  }: {
    c: StoredChat
    launch: Promise<ChatMessage | null>
    subagents: SavedSubagent[]
    /** The background commands its turn left (the phase's `task` events update them). */
    tasks: SavedTask[]
    /** Rewrite the launching reply's metadata (with why the phase ended, once it has). */
    rewrite(ended: string | null): void
    ids: Parameters<typeof codingFrames>[1] & { bgTaskId: string }
    session: CodingSessionHandle | null
    /** Its script: `CODING_BACKGROUND_PHASE`, or the one whose writer asks for an approval. */
    phase: readonly BackgroundFrame[]
    /** The requests its turn asked (those still pending when it ends are carried on); the phase adds its own. */
    carried?: Set<string>
  }) => {
    const taskId = ids.bgTaskId
    const sessionId = c.row.session_id
    const since = iso(ctx.now())
    /** The requests that are the phase's to close when it ends. */
    const asked = carried ?? new Set<string>()
    /** The reply that launched it, once its turn saved it. */
    let launched: ChatMessage | null = null
    /** Its frames, ready to send; `answer`: what a stop made it say, which a test's limit never holds back. */
    const prep = (
      frames: readonly BackgroundFrame[],
      answer = false,
    ): (BackgroundFrame & { answer?: true })[] =>
      codingFrames(frames, { ...ids, taskId }).map((f: BackgroundFrame) => ({
        ...f,
        of: f.of?.replaceAll(CODING_SESSION, sessionId),
        awaits: f.awaits?.replaceAll(CODING_HITL, ids.hitlId ?? CODING_HITL),
        delayMs: (f.delayMs ?? 0) + backgroundStretchMs,
        ...(answer ? { answer: true as const } : {}),
      }))
    /** The script's own name for a subagent (its ids are built on the session's placeholder). */
    const scripted = (subagentId: string) => subagentId.replaceAll(sessionId, CODING_SESSION)
    let queue = prep(phase)
    const stopped = new Set<string>()
    let endReason = 'done'
    let seq = 0
    let cycles = 0
    /** The root's open cycle: its id on the stream, its text, its calls and where each came. */
    let cycle: {
      id: string
      text: string
      broke: boolean
      calls: SavedToolCall[]
      offsets: Record<string, number>
      at: number
    } | null = null
    const openCycle = () => ({
      id: `${taskId}-cycle-${++cycles}`,
      text: '',
      broke: false,
      calls: [] as SavedToolCall[],
      offsets: {} as Record<string, number>,
      at: ctx.now(),
    })
    /** A WORKING status of the phase's own task whose `metadata` says `meta` (the cycle marks). */
    const marked = (meta: Record<string, unknown>): MockFrame => ({
      data: {
        statusUpdate: {
          taskId,
          contextId: sessionId,
          status: { state: 'TASK_STATE_WORKING', timestamp: iso(ctx.now()) },
          metadata: meta,
        },
      },
    })
    /** Cuts the wait for the next frame short (a stop, a hand-over). */
    let wake: (() => void) | null = null
    const publish = () =>
      session?.setBackground({
        task_id: taskId,
        since,
        subagents: subagents.map((x) => ({
          id: x.id,
          title: typeof x.title === 'string' ? x.title : null,
          parent_id: typeof x.parent_id === 'string' ? x.parent_id : null,
          agent_type: typeof x.role === 'string' ? x.role : null,
          model: (x.model as { id?: string; name?: string } | undefined) ?? null,
          state: typeof x.state === 'string' ? x.state : null,
          started_at: typeof x.started_at === 'string' ? x.started_at : null,
          ended_at: typeof x.ended_at === 'string' ? x.ended_at : null,
        })),
        tasks: sessionTaskRows(tasks),
      })
    const closeCycle = () => {
      const open = cycle
      cycle = null
      if (!open || (!open.text.trim() && !open.calls.length)) return
      const saved: ChatMessage = {
        ...msg(sessionId, 'assistant', open.text, ctx.now()),
        duration_ms: Math.max(0, ctx.now() - open.at),
        metadata: {
          coding_agent: {
            capture_policy: 'metadata_only',
            tool_calls: open.calls.map((x) => ({ ...x, name: x.name || String(x.kind) })),
            reply_offsets: open.offsets,
            background: { task_id: taskId, origin: 'task-notification' },
          },
        },
      }
      c.messages.push(saved)
      c.row = { ...c.row, updated_at: iso(ctx.now()) }
      // The contract's mark: the cycle is saved, as this message.
      bg.subscribers.push(
        marked({
          background_cycle_ended: {
            cycle_id: open.id,
            message_id: saved.id,
            origin: 'task-notification',
          },
        }),
      )
    }
    const observe = (f: MockFrame) => {
      for (const d of dataParts(f)) {
        noteCodingAsk(c, d)
        // A request a subagent asked while the phase runs: stored for the chat, as a turn's is, under the phase's task.
        if (d.type === 'hitl' && typeof d.id === 'string' && !c.hitl.some((h) => h.id === d.id)) {
          const row = hitlRow(
            sessionId,
            c.row.agent_id ?? '',
            'tool_approval',
            (typeof d.question === 'object' ? d.question : null) as HitlDto['question'],
            ctx.now(),
            d.id,
          )
          // A coding approval keeps `execution.task_id` null (contract revision 2: one pending row per task id).
          row.execution = { ...row.execution, origin: 'coding_agent', task_id: null }
          c.hitl.push(row)
          asked.add(d.id)
          continue
        }
        // A background command's news: kept in the launching reply and the session's `background`.
        if (d.event === 'task') {
          foldTaskEvent(tasks, d)
          rewrite(null)
          publish()
          continue
        }
        if (typeof d.subagent === 'string' || d.event === 'subagent') {
          foldSubagentEvent(subagents, d, launched?.content.length ?? 0)
          // A subagent that went idle ends the agent's cycle open before it.
          if (d.event === 'subagent' && d.state === 'idle') closeCycle()
          rewrite(null)
          publish()
          continue
        }
        if (d.event !== 'message' && d.event !== 'tool') continue
        cycle ??= openCycle()
        if (d.event === 'message' && d.final !== true && typeof d.text === 'string') {
          cycle.text += `${cycle.broke && cycle.text ? '\n\n' : ''}${d.text}`
          cycle.broke = false
        } else if (d.event === 'tool') {
          cycle.broke = true
          if (typeof d.tool_id === 'string' && !(d.tool_id in cycle.offsets))
            cycle.offsets[d.tool_id] = cycle.text.length
          foldToolEvent(cycle.calls, d)
        }
      }
    }
    /** The root's own work, which opens a cycle when none is open. */
    const rootWork = (f: MockFrame) =>
      dataParts(f).some(
        (d) =>
          typeof d.subagent !== 'string' &&
          ((d.event === 'message' && d.final !== true) || d.event === 'tool'),
      )
    /**
     * Out it goes, with the next `seq` on its event (the phase's own, from 1), and the contract's mark on a cycle's
     * first frame (`metadata.background_cycle`).
     */
    const send = (f: MockFrame) => {
      const stamped = JSON.parse(JSON.stringify(f.data).replace(/"seq":\d+/, `"seq":${++seq}`)) as {
        statusUpdate?: { metadata?: Record<string, unknown> }
      }
      if (rootWork(f) && !cycle && stamped.statusUpdate) {
        cycle = openCycle()
        stamped.statusUpdate.metadata = {
          ...stamped.statusUpdate.metadata,
          // As the real server: what started it is known only once it is saved (`background_cycle_ended.origin`).
          background_cycle: {
            cycle_id: cycle.id,
            origin: null,
            started_at: iso(cycle.at),
          },
        }
      }
      const out = { ...f, data: stamped }
      bg.subscribers.push(out)
      observe(out)
    }
    /**
     * The answer to the request `f` carries (`resolved`, `rejected`), once given; null when the phase ended, or the
     * subagent that asked was stopped, first.
     */
    const answerTo = (f: BackgroundFrame) => {
      const part = dataParts(f).find((d) => d.type === 'hitl' || d.event === 'approval')
      const hitlId = part?.type === 'hitl' ? part.id : (part?.hitl_id ?? f.awaits)
      return new Promise<string | null>((resolve) => {
        const check = () => {
          const row = c.hitl.find((h) => h.id === hitlId)
          if (!row || !bg.live || (f.of && stopped.has(f.of))) return resolve(null)
          if (row.status !== 'pending') return resolve(row.status)
          setTimeout(check, 100)
        }
        check()
      })
    }
    const finish = (reason: string) => {
      if (!bg.live) return
      closeCycle()
      // Its requests nobody answered: a hand-over carries them on, still pending under the same id, for the next turn
      // to ask again (contract revision 2); any other end means they can no longer reach the agent (`close_open`).
      for (const h of c.hitl)
        if (asked.has(h.id) && h.status === 'pending') {
          if (reason === 'handed_over') {
            ;(c.carried ??= new Set()).add(h.id)
            ;(h as HitlDto & { carried?: boolean }).carried = true
            continue
          }
          h.status = 'canceled'
          h.resolved_at = iso(ctx.now())
        }
      send({ data: codingFrames([codingBackgroundEnded(reason)], { ...ids, taskId })[0]?.data })
      bg.live = false
      rewrite(reason)
      session?.setBackground(null)
      bg.subscribers.end()
    }
    const bg: BackgroundTask = {
      sessionId,
      agentId: c.row.agent_id ?? '',
      live: true,
      subscribers: turnSubscribers(BACKGROUND_REPLAY_FRAMES),
      stop(subagentId) {
        const sub = subagents.find((x) => x.id === subagentId)
        if (!sub) return 'not_found'
        if (!bg.live || sub.state === 'idle' || stopped.has(subagentId)) return 'not_running'
        stopped.add(subagentId)
        const said = codingBackgroundStopped(scripted(subagentId))
        queue = [
          ...(said ? prep([{ ...said, delayMs: 40 }], true) : []),
          ...prep([codingBackgroundStopNote([String(sub.title ?? subagentId)])], true),
          ...queue.filter((f) => f.of !== subagentId),
        ]
        wake?.()
        return 'asked'
      },
      stopAll() {
        if (!bg.live) return false
        const working = subagents.filter((x) => x.state !== 'idle' && !stopped.has(x.id))
        for (const x of working) stopped.add(x.id)
        endReason = 'stopped'
        queue = [
          ...working.flatMap((x) => {
            const said = codingBackgroundStopped(scripted(x.id))
            return said ? prep([{ ...said, delayMs: 40 }], true) : []
          }),
          ...(working.length
            ? prep([codingBackgroundStopNote(working.map((x) => String(x.title ?? x.id)))], true)
            : []),
        ]
        wake?.()
        return true
      },
      handOver() {
        queue = []
        wake?.()
        finish('handed_over')
      },
      dispose() {
        queue = []
        bg.live = false
        wake?.()
        bg.subscribers.end()
      },
    }
    backgroundTasks.set(taskId, bg)
    publish()
    /** Wait `ms`, or (null) until a test lets more frames go; a stop or a hand-over cuts either short. */
    const pause = (ms: number | null) =>
      new Promise<void>((resolve) => {
        const timer = ms === null ? undefined : setTimeout(done, ms)
        function done() {
          clearTimeout(timer)
          wake = null
          backgroundWaiters.delete(done)
          resolve()
        }
        wake = done
        if (ms === null) backgroundWaiters.add(done)
      })
    void (async () => {
      // It plays once its turn has saved the reply that launched it; a turn that didn't answer leaves nothing to play.
      launched = await launch
      if (!bg.live) return
      if (!launched) {
        bg.dispose()
        session?.setBackground(null)
        return
      }
      rewrite(null)
      while (bg.live) {
        const next = queue[0]
        if (!next) break
        // A test holds the script here; what a stop made it say goes on.
        if (!next.answer && backgroundAllowed !== null && backgroundAllowed <= 0) {
          await pause(null)
          continue
        }
        const f = queue.shift()!
        if (!f.answer && backgroundAllowed !== null) backgroundAllowed--
        if (f.delayMs) await pause(f.delayMs)
        if (!bg.live) return
        // A stopped subagent's own frames never go out, the one a stop cut the wait for included.
        if (f.of && stopped.has(f.of)) continue
        send(f)
        // A subagent's request: the phase waits for its answer, then says what followed.
        if (f.hold) {
          const answer = await answerTo(f)
          if (answer) queue = [...prep(codingBackgroundApprovalSettled(answer), true), ...queue]
        }
      }
      finish(endReason)
    })()
  }
  /**
   * A coding session's turn (a2a_dispatch.rs coding dispatch, sessions/turn.rs `run_harness_turn_sse`). Refused before
   * any frame while sessions are off (403 `-32610` under the request's id, sessions/admission.rs) or while a turn holds
   * the session (409 `-32608`). Otherwise the chat is retitled from its first message while it has no reply
   * (`ensure_coding_chat_session`), the user row is saved only when the client doesn't own it (no
   * `metadata.session_id`), and the turn streams: opening with the `sandbox` frame while the session's sandbox isn't
   * running (which then runs), and saving what the agent said when it ends (coding/turn.rs `drive_turn`), completed or
   * cancelled, with its tool calls (`reply_metadata`). As the server's, a turn runs on when its reader stops reading;
   * only `tasks/cancel` ends it early. Refused before any frame too when every session is in use (409 `-32611`).
   */
  const codingDispatch = (
    c: StoredChat,
    message: string,
    clientOwnsUser: boolean,
    rpcId: unknown,
    stretchMs = 0,
    forced?: CodingScenario,
  ): Response => {
    const sessionId = c.row.session_id
    const picked = forced ?? fixedScenario ?? ctx.scenario()
    const scenario: CodingScenario = isCodingScenario(picked) ? picked : 'coding-plain'
    if (scenario === 'coding-sessions-off' || ctx.hasVariant?.('coding-off'))
      return HttpResponse.json(
        {
          jsonrpc: '2.0',
          id: rpcId ?? null,
          error: {
            code: -32610,
            message: SESSIONS_OFF,
            data: { error: SESSIONS_OFF, code: 'harness_sessions_disabled' },
          },
        },
        { status: 403 },
      )
    const busy = [...codingTasks.values()].some((t) => t.live && t.sessionId === sessionId)
    if (scenario === 'coding-busy' || busy)
      return rpcError(409, -32608, 'another turn is already running for this session')
    // A background phase is no turn: a new message takes the session over and the phase ends `handed_over`.
    for (const bg of backgroundTasks.values()) if (bg.sessionId === sessionId) bg.handOver()
    // sessions/room.rs: every running session of the harness agent is mid-turn, so none could be suspended for room.
    if (scenario === 'coding-limit-refused') return rpcError(409, -32611, CODING_SESSION_LIMIT_TEXT)
    if (
      c.row.title === CODING_SESSION_TITLE &&
      message.trim() &&
      !c.messages.some((m) => m.role === 'assistant')
    )
      c.row = { ...c.row, title: codingTitle(message) }
    if (!clientOwnsUser) c.messages.push(msg(sessionId, 'user', message, ctx.now()))
    const session = ctx.codingSession?.(sessionId) ?? null
    const setState = (state: string) => {
      if (session) session.setRuntimeState(state)
      else c.row = { ...c.row, runtime_state: state }
    }
    // Only a turn that runs starts its sandbox; one that cannot start leaves the session as it was.
    const launchesPhase =
      scenario === 'coding-background' ||
      scenario === 'coding-background-long' ||
      scenario === 'coding-background-approval' ||
      scenario === 'coding-background-carried' ||
      scenario === 'coding-background-commands'
    const runs =
      scenario === 'coding-plain' ||
      scenario === 'coding-subagents' ||
      launchesPhase ||
      scenario === 'coding-carried' ||
      scenario === 'coding-fails-midway'
    const wakes = runs && (session?.runtimeState ?? c.row.runtime_state) !== 'running'
    if (wakes) setState('starting')
    const script = CHAT_SCENARIOS[scenario]
    const taskId = id('0de')
    const ids = {
      taskId,
      sessionId,
      harness: c.row.harness ?? '',
      ts: iso(ctx.now()),
      hitlId: id('h'),
      // Its subagents work on after its answer, in a phase of their own (`coding-background`, `…-approval`, `…-carried`).
      ...(launchesPhase ? { bgTaskId: id('0bg') } : {}),
    }
    const frames = codingFrames(
      wakes
        ? [
            codingSandboxFrame,
            { ...script[0], delayMs: CODING_SANDBOX_START_MS },
            ...script.slice(1),
          ]
        : script,
      ids,
    ).map((f) => (stretchMs ? { ...f, delayMs: (f.delayMs ?? 0) + stretchMs } : f))
    const carriedOn = takeCarried(c, taskId)
    if (carriedOn.frames.length) {
      // The new turn takes up what the phase it took over left open, before its own work (whose seqs follow).
      const at = Math.max(
        0,
        frames.findIndex((f) => JSON.stringify(f.data ?? '').includes('"seq":')),
      )
      frames.splice(
        at,
        frames.length - at,
        ...carriedOn.frames,
        ...shiftSeq(frames.slice(at), carriedOn.seqs),
      )
    }
    let reply = ''
    const toolCalls: SavedToolCall[] = []
    const subagents: SavedSubagent[] = []
    const tasks: SavedTask[] = []
    /** Where each of the turn's own calls came in its reply. */
    const offsets: Record<string, number> = {}
    /** Something came after the reply's last piece: the next piece starts a paragraph (coding/reply.rs). */
    let broke = false
    let started = !wakes
    /** How the turn ended, from its terminal frame (the server's `last_turn_state`). */
    let outcome: 'completed' | 'failed' | 'canceled' = 'completed'
    /** The reply it saved, which its background phase rewrites. */
    let savedReply: ChatMessage | null = null
    /** The requests it asked: those still pending when it ends are carried into its phase. */
    const turnAsked = new Set<string>()
    let resolveLaunch: (saved: ChatMessage | null) => void = () => undefined
    const launch = new Promise<ChatMessage | null>((resolve) => {
      resolveLaunch = resolve
    })
    /**
     * Its subagents work on in a phase of their own, which starts when the turn names it (early, on a `working` frame,
     * or on its terminal frame) and rewrites the saved reply's subagents as they change (sessions/background/snapshot.rs).
     */
    const beginBackground = () => {
      const bgTaskId = ids.bgTaskId
      if (!bgTaskId || backgroundTasks.has(bgTaskId)) return
      startBackground({
        c,
        launch,
        subagents,
        tasks,
        rewrite: (ended) => {
          if (!savedReply) return
          const meta = codingReplyMetadata(toolCalls, subagents, offsets, tasks)
          savedReply.metadata = meta && {
            coding_agent: {
              ...meta.coding_agent,
              background_task_id: bgTaskId,
              ...(ended ? { background_ended: { reason: ended, at: iso(ctx.now()) } } : {}),
            },
          }
        },
        ids: { ...ids, bgTaskId },
        session,
        phase:
          scenario === 'coding-background-approval'
            ? CODING_BACKGROUND_APPROVAL_PHASE
            : scenario === 'coding-background-carried'
              ? CODING_BACKGROUND_CARRIED_PHASE
              : scenario === 'coding-background-commands'
                ? CODING_BACKGROUND_COMMANDS_PHASE
                : CODING_BACKGROUND_PHASE,
        carried: turnAsked,
      })
    }
    let inject: (frame: MockFrame) => void = () => undefined
    const task = {
      sessionId,
      agentId: c.row.agent_id ?? '',
      live: true,
      cancel: new AbortController(),
      subscribers: turnSubscribers(),
      steer(text: string) {
        const row: ChatMessage = {
          ...msg(sessionId, 'user', text, ctx.now()),
          metadata: { coding_agent: { steered: { turn_task_id: taskId } } },
        }
        c.messages.push(row)
        inject(codingFrames([codingSteeredFrame(row.id, text)], ids)[0]!)
        return { message_id: row.id, turn_task_id: taskId }
      },
      end() {
        if (!task.live) return
        task.live = false
        session?.setRunningTurn(null, task.cancel.signal.aborted ? 'canceled' : outcome)
        // A turn that ran leaves its session running (an open answers `starting`; the first turn finds it up).
        if (runs && (session?.runtimeState ?? c.row.runtime_state) === 'starting')
          setState('running')
        if (reply.trim()) {
          savedReply = {
            ...msg(sessionId, 'assistant', reply, ctx.now()),
            metadata: codingReplyMetadata(toolCalls, subagents, offsets, tasks),
          }
          c.messages.push(savedReply)
          c.row = { ...c.row, updated_at: iso(ctx.now()) }
        }
        // The turn answered with subagents still at work: its background phase plays (one it never named starts now);
        // a turn that didn't answer leaves its phase nothing to play.
        const launches = !!savedReply && !task.cancel.signal.aborted && outcome === 'completed'
        if (launches) beginBackground()
        resolveLaunch(launches ? savedReply : null)
      },
    }
    codingTasks.set(taskId, task)
    session?.setRunningTurn(taskId)
    // As the server's, the turn runs on when its reader leaves, until it ends or `tasks/cancel` cuts it short.
    return serverTurnResponse(frames, {
      interrupt: { signal: task.cancel.signal, ending: codingFrames([codingCanceledFrame], ids) },
      inject: (push) => {
        inject = push
      },
      onFrame: (f) => {
        task.subscribers.push(f)
        const update = (
          f.data as
            | { statusUpdate?: { status?: { state?: string }; metadata?: Record<string, unknown> } }
            | undefined
        )?.statusUpdate
        const state = update?.status?.state
        if (state === 'TASK_STATE_FAILED') outcome = 'failed'
        else if (state === 'TASK_STATE_CANCELED') outcome = 'canceled'
        // Early naming: the turn says its phase started before it drains, and the phase can be read from then on.
        if (state === 'TASK_STATE_WORKING' && update?.metadata?.background_task_id)
          beginBackground()
        if (!started && frameKind(f) !== 'sandbox') {
          started = true
          setState('running')
        }
        for (const d of dataParts(f)) {
          noteCodingAsk(c, d)
          // A pending coding approval (`hitl_frame_sse`): the request the turn waits on, stored for the chat.
          if (d.type === 'hitl' && typeof d.id === 'string' && !c.hitl.some((h) => h.id === d.id)) {
            const row = hitlRow(
              sessionId,
              c.row.agent_id ?? '',
              'tool_approval',
              (typeof d.question === 'object' ? d.question : null) as HitlDto['question'],
              ctx.now(),
              d.id,
            )
            // A coding approval keeps `execution.task_id` null, as the real server does (contract revision 2).
            row.execution = { ...row.execution, origin: 'coding_agent', task_id: null }
            c.hitl.push(row)
            turnAsked.add(d.id)
          }
          // A background command is kept beside the reply, never in it.
          if (d.event === 'task') {
            foldTaskEvent(tasks, d)
            continue
          }
          // A subagent's own text and calls are its own, never the reply's (coding/reply.rs).
          if (typeof d.subagent === 'string' || d.event === 'subagent') {
            if (d.event === 'subagent' && !subagents.some((x) => x.id === d.id)) broke = true
            foldSubagentEvent(subagents, d, reply.length)
            continue
          }
          if (d.event === 'message' && d.final !== true && typeof d.text === 'string') {
            reply += `${broke && reply ? '\n\n' : ''}${d.text}`
            broke = false
          } else if (d.event === 'tool' || d.event === 'thought' || d.event === 'plan') broke = true
          if (d.event === 'tool' && typeof d.tool_id === 'string' && !(d.tool_id in offsets))
            offsets[d.tool_id] = reply.length
          foldToolEvent(toolCalls, d)
        }
      },
      // The turn waits on its approval until the request is answered (or the turn is cancelled, which closes it).
      holdAfter: (f) => {
        // A turn that answers with its request still pending carries it into its phase: it doesn't wait for it.
        if (scenario === 'coding-background-carried') return undefined
        const asked = dataParts(f).find((d) => d.type === 'hitl')
        const row = asked && c.hitl.find((h) => h.id === asked.id)
        if (!row) return undefined
        // One it took over from a phase: it waits for the answer, then the subagent goes on (`carriedOn.settled`).
        if (carriedOn.asked.has(row.id))
          return answered(row, task.cancel.signal).then((answer) =>
            carriedOn.settled(row.id, answer),
          )
        return answered(row, task.cancel.signal).then((answer) =>
          codingFrames(codingSubagentApprovalSettled(answer), ids),
        )
      },
      onDone: () => {
        task.end()
        task.subscribers.end()
      },
    })
  }
  startCodingTurn = (sessionId, text, stretchMs, scenario) => {
    const c = chats.get(sessionId)
    if (!c?.row.harness) return null
    c.messages.push(msg(sessionId, 'user', text, ctx.now()))
    // Its reader leaves at once; as the server's, the turn runs on.
    void codingDispatch(c, text, true, null, stretchMs, scenario).body?.cancel()
    return (
      [...codingTasks.entries()].find(([, t]) => t.live && t.sessionId === sessionId)?.[0] ?? null
    )
  }
  /** Uploaded files by id, unattached until a message claims them (`chat_message_files`). */
  const files = new Map<string, { part: FilePart; sessionId: string; messageId: string | null }>()
  return [
    // GET /api/chat/sessions: own-only, updated_at DESC, keyset (chat/routes.rs:157).
    http.get('/api/chat/sessions', ({ request }) => {
      const denied = guard()
      if (denied) return denied
      seed(ctx)
      const url = new URL(request.url)
      const limit = Math.min(100, Math.max(1, Number(url.searchParams.get('limit')) || 50))
      const agentId = url.searchParams.get('agent_id')
      const cursor = url.searchParams.get('cursor')
      // `?surface=<name>` lists that surface's `<name>_` sessions; the general list hides every namespaced id
      // except the platform's own `ses_` (routes.rs `surface_predicate`).
      const surface = url.searchParams.get('surface')
      const inScope = (sid: string) =>
        surface ? sid.startsWith(`${surface}_`) : !sid.includes('_') || sid.startsWith('ses_')
      const rows = [...chats.values()]
        .filter(
          (c) =>
            c.row.user_id === ctx.userId() &&
            (!agentId || c.row.agent_id === agentId) &&
            inScope(c.row.session_id),
        )
        .map(listRow)
        .sort(
          (a, b) =>
            (b.updated_at ?? '').localeCompare(a.updated_at ?? '') ||
            b.session_id.localeCompare(a.session_id),
        )
      const start = cursor ? Math.max(0, rows.findIndex((r) => r.session_id === cursor) + 1) : 0
      const page = rows.slice(start, start + limit)
      const has_more = start + limit < rows.length
      return HttpResponse.json({
        data: page,
        has_more,
        next_cursor: has_more ? page[page.length - 1]!.session_id : null,
        prev_cursor: null,
      })
    }),

    // POST /api/chat/sessions: a known own session_id returns the existing row (routes.rs:332-345).
    http.post('/api/chat/sessions', async ({ request }) => {
      const denied = guard()
      if (denied) return denied
      seed(ctx)
      const body = (await request.json().catch(() => ({}))) as {
        session_id?: string
        agent_id?: string
        first_prompt?: string
        model?: string
        effort?: string
      }
      // The server titles synchronously with an LLM call (routes.rs:365-370); `create-slow` makes it slow.
      const delay =
        createDelayMs ?? ((fixedScenario ?? ctx.scenario()) === 'create-slow' ? 25_000 : 0)
      if (delay) await new Promise((r) => setTimeout(r, delay))
      const sid = body.session_id?.trim()
      if (sid && chats.has(sid)) {
        const existing = own(sid)
        if (!existing) return text('session_id already in use', 409)
        // quirk: §10.12 — status_code says 201 on this 200 too; same SessionData as a fresh create.
        return HttpResponse.json(
          { data: sessionData(existing.row), status_code: 201, message: '' },
          { status: 200 },
        )
      }
      const agent = body.agent_id
        ? ctx.agents().find((a) => a.id === body.agent_id || a.name === body.agent_id)
        : undefined
      if (body.agent_id && !agent) return text('agent not found', 400)
      const now = ctx.now()
      const title = body.first_prompt?.trim()
        ? body.first_prompt.trim().replace(/\s+/g, ' ').slice(0, 60)
        : 'New chat'
      const newId = sid || id('s')
      const created = {
        row: row(ctx, newId, agent?.id ?? null, agent?.name ?? null, title, now, now),
        messages: [],
        hitl: [],
      }
      chats.set(newId, created)
      if (body.model || body.effort)
        modelPicks.set(newId, { model: body.model ?? null, effort: body.effort ?? null })
      return HttpResponse.json(
        { data: sessionData(created.row), status_code: 201, message: '' },
        { status: 201 },
      )
    }),

    // GET /api/chat/model-options: what a chat not created yet may pick; no `agent_id` is no agent chosen.
    http.get('/api/chat/model-options', ({ request }) => {
      const denied = guard()
      if (denied) return denied
      const agentId = new URL(request.url).searchParams.get('agent_id')
      return HttpResponse.json({
        data: modelViewOf(agentId, isCodingAgent(agentId), undefined),
      })
    }),

    // GET and PUT /api/chat/sessions/{id}/model: the chat's own pick, judged against what its agent allows.
    http.get('/api/chat/sessions/:id/model', ({ params }) => {
      const denied = guard()
      if (denied) return denied
      seed(ctx)
      const c = own(String(params.id))
      if (!c) return new HttpResponse(null, { status: 404 })
      const agentId = c.row.agent_id
      const coding = c.row.is_coding_agent || isCodingAgent(agentId)
      return HttpResponse.json({
        data: modelViewOf(agentId, coding, modelPicks.get(c.row.session_id)),
      })
    }),
    http.put('/api/chat/sessions/:id/model', async ({ params, request }) => {
      const denied = guard()
      if (denied) return denied
      seed(ctx)
      const c = own(String(params.id))
      if (!c) return new HttpResponse(null, { status: 404 })
      const body = (await request.json().catch(() => ({}))) as {
        model?: string | null
        effort?: string | null
      }
      const agentId = c.row.agent_id
      const coding = c.row.is_coding_agent || isCodingAgent(agentId)
      const before = modelViewOf(agentId, coding, modelPicks.get(c.row.session_id))
      if (typeof body.model === 'string') {
        if (before.decided_by !== 'you')
          return modelRefusal(409, 'model_decided_elsewhere', 'the model is decided elsewhere')
        if (!before.models.some((m) => m.model === body.model))
          return modelRefusal(409, 'model_not_allowed', 'that model is not allowed for this chat')
      }
      if (typeof body.effort === 'string' && !before.efforts.includes(body.effort))
        return modelRefusal(400, 'invalid_effort', 'that effort is not offered for this chat')
      const kept = modelPicks.get(c.row.session_id)
      const next = {
        model: body.model === undefined ? (kept?.model ?? null) : body.model,
        effort: body.effort === undefined ? (kept?.effort ?? null) : body.effort,
      }
      modelPicks.set(c.row.session_id, next)
      return HttpResponse.json({ data: modelViewOf(agentId, coding, next) })
    }),

    // PUT: bare row, no trim or cap (routes.rs:490).
    http.put('/api/chat/sessions/:id', async ({ params, request }) => {
      const denied = guard()
      if (denied) return denied
      const c = own(String(params.id))
      if (!c) return new HttpResponse(null, { status: 404 })
      const body = (await request.json().catch(() => ({}))) as { title?: string }
      if (typeof body.title === 'string')
        c.row = { ...c.row, title: body.title, updated_at: iso(ctx.now()) }
      return HttpResponse.json(chatSession(c.row))
    }),

    // DELETE: 204; fails when the chat has requests (hitl_requests FK has no cascade, 0007_hitl.sql:36).
    http.delete('/api/chat/sessions/:id', ({ params }) => {
      const denied = guard()
      if (denied) return denied
      const c = own(String(params.id))
      if (!c) return new HttpResponse(null, { status: 404 })
      // A coding session's chat is deleted as every harness session is (chat/routes.rs `delete_harness_session`,
      // sessions/delete.rs): never while a turn holds it (409 `session_busy`), and with its session. Its approvals
      // name no chat, so they never block it.
      if (c.row.harness) {
        const session = ctx.codingSession?.(c.row.session_id) ?? null
        const running = [...codingTasks.values()].some(
          (t) => t.live && t.sessionId === c.row.session_id,
        )
        if (running || session?.busy)
          return HttpResponse.json(
            { error: 'a turn is using this session', code: 'session_busy' },
            { status: 409 },
          )
        if (session) session.remove()
        else chats.delete(c.row.session_id)
        return new HttpResponse(null, { status: 204 })
      }
      if (c.hitl.length) return text('internal error', 500)
      chats.delete(String(params.id))
      return new HttpResponse(null, { status: 204 })
    }),

    // GET messages: newest page ascending; page older with ?prev_cursor= (routes.rs:611).
    http.get('/api/chat/sessions/:id/messages', ({ params, request }) => {
      const denied = guard()
      if (denied) return denied
      seed(ctx)
      const c = own(String(params.id))
      if (!c) return new HttpResponse(null, { status: 404 })
      const url = new URL(request.url)
      // `?mock=probe-500` (v1c M2): the Open chat probe (limit=1) fails; chat history still loads.
      if (url.searchParams.get('limit') === '1' && ctx.hasVariant?.('probe-500'))
        return text('internal error', 500)
      const limit = Math.min(500, Math.max(1, Number(url.searchParams.get('limit')) || 100))
      const before = url.searchParams.get('prev_cursor')
      const all = c.messages
      const end = before
        ? Math.max(
            0,
            all.findIndex((m) => m.id === before),
          )
        : all.length
      const start = Math.max(0, end - limit)
      const page = all.slice(start, end)
      const has_more = start > 0
      return HttpResponse.json({
        data: page,
        has_more,
        next_cursor: has_more ? (page[page.length - 1]?.id ?? null) : null,
        prev_cursor: page[0]?.id ?? null,
        hitl: c.hitl,
      })
    }),

    // POST messages: bare ChatMessage; cost_usd as a Decimal string (models.rs).
    // POST /api/chat/sessions/{id}/files: multipart, max 10 files within per-type limits, rows unattached
    // (routes.rs::upload_files). A partial failure rolls the whole batch back, so this
    // either stores all of them or none.
    http.post('/api/chat/sessions/:id/files', async ({ params, request }) => {
      const denied = guard()
      if (denied) return denied
      const c = own(String(params.id))
      if (!c) return new HttpResponse(null, { status: 404 })
      const picked = await readUploadedFiles(request)
      if (picked.length > MAX_FILES_PER_UPLOAD) return text('too many files (max 10)', 400)
      const over = picked.find((f) => f.size > uploadLimit(f).bytes)
      if (over) {
        const limit = uploadLimit(over)
        return text(
          `file '${over.name}' is over the ${limit.bytes / MIB} MB limit for ${limit.label} files`,
          413,
        )
      }
      const rows = picked.map((f) => {
        const fileId = id('f')
        const mime = f.type || 'application/octet-stream'
        files.set(fileId, {
          part: { id: fileId, name: f.name, size: f.size, mime },
          sessionId: c.row.session_id,
          messageId: null,
        })
        // The server answers with the raw row, whose field names differ from `FilePart`.
        return { id: fileId, filename: f.name, mime_type: mime, size_bytes: f.size }
      })
      return HttpResponse.json(rows, { status: 201 })
    }),

    // POST /api/transcribe (transcribe.rs): one multipart `file` → `{text}`; plain-text errors, 503 without a key.
    http.post('/api/transcribe', async ({ request }) => {
      const denied = guard()
      if (denied) return denied
      if (ctx.hasVariant?.('transcribe-unconfigured'))
        return text(
          'Transcription needs an OpenAI API key: add one in the setup guide or Settings → Secrets.',
          503,
        )
      if (!(await readUploadedFiles(request)).length) return text('No audio file provided', 400)
      return HttpResponse.json({ text: 'Hello from the mock microphone.' })
    }),

    // GET /api/chat/files/{id}/download: the real route redirects to presigned storage; a
    // mock has no bytes, so this only proves the id resolves and is the caller's.
    http.get('/api/chat/files/:fileId/download', ({ params }) => {
      const f = files.get(String(params.fileId))
      if (!f || !own(f.sessionId)) return new HttpResponse(null, { status: 404 })
      return new HttpResponse(new Blob([f.part.name]), {
        status: 200,
        headers: { 'Content-Type': f.part.mime || 'application/octet-stream' },
      })
    }),

    http.post('/api/chat/sessions/:id/messages', async ({ params, request }) => {
      const denied = guard()
      if (denied) return denied
      const c = own(String(params.id))
      if (!c) return new HttpResponse(null, { status: 404 })
      const body = (await request.json().catch(() => ({}))) as {
        role?: string
        content?: string
        file_ids?: string[]
        usage?: Record<string, unknown>
        error?: { message?: string }
        file_parts?: unknown
      }
      if (body.role !== 'user' && body.role !== 'assistant')
        return text('role must be "user" or "assistant"', 400)
      if (body.error && body.role !== 'assistant')
        return text('error is only for assistant messages', 400)
      if (body.role === 'assistant' && saveFails) return text('internal error', 500)
      // Claim the named files, all or nothing: an id that is unknown, another session's or
      // already attached is a 400 (routes.rs "invalid or already attached file_ids").
      const claimed = [...new Set(body.file_ids ?? [])].map((fid) => files.get(fid))
      if (claimed.some((f) => !f || f.sessionId !== c.row.session_id || f.messageId !== null))
        return text('invalid or already attached file_ids', 400)
      const m = msg(c.row.session_id, body.role, String(body.content ?? ''), ctx.now())
      for (const f of claimed) if (f) f.messageId = m.id
      const u = body.usage ?? {}
      const saved: ChatMessage = {
        ...m,
        input_tokens: typeof u.input_tokens === 'number' ? u.input_tokens : null,
        output_tokens: typeof u.output_tokens === 'number' ? u.output_tokens : null,
        model: typeof u.model === 'string' ? u.model : null,
        duration_ms: typeof u.duration_ms === 'number' ? u.duration_ms : null,
        // quirk: §10.12 — rust_decimal serialises as a string.
        cost_usd: typeof u.cost_usd === 'number' ? u.cost_usd.toFixed(8) : null,
        usage_estimated: typeof u.estimated === 'boolean' ? u.estimated : null,
        trace_id: typeof u.trace_id === 'string' ? u.trace_id : null,
        // As the server stores a failed turn (chat/models.rs turn_error_metadata).
        metadata: body.error
          ? {
              turn_error: {
                message: String(body.error.message ?? '').slice(0, 4000),
                source: 'agent',
              },
            }
          : null,
        // Stored as sent (routes.rs `file_parts_json`): the Weave dock keeps its view on the message here.
        ...(body.file_parts != null
          ? { file_parts: body.file_parts as ChatMessage['file_parts'], has_file_parts: true }
          : {}),
      }
      // `list_messages` hydrates `file_parts` from the file rows, so the stored message
      // carries them and a reload renders the same chips the live turn showed.
      const parts = claimed.flatMap((f) => (f ? [f.part] : []))
      const withFiles: ChatMessage = parts.length
        ? { ...saved, file_parts: parts, has_file_parts: true }
        : saved
      c.messages.push(withFiles)
      c.row = { ...c.row, updated_at: withFiles.timestamp }
      return HttpResponse.json(withFiles, { status: 201 })
    }),

    // GET /api/flows/{flow_id}: owner-scoped {flow, steps}, steps by step_order (flows.rs:143-175).
    http.get('/api/flows/:id', ({ params }) => {
      const denied = guard()
      if (denied) return denied
      const id = String(params.id)
      const steps = flows.get(id)
      if (!steps) return new HttpResponse(null, { status: 404 })
      // The server's full shape (flows.rs `Flow`, `FlowStep`), so the Flows page can open it too: one step per
      // call, a second and a half apart, the flow done when its last step is.
      const meta = flowMeta.get(id) ?? { at: Date.now(), sessionId: '', title: null }
      const iso = (ms: number) => new Date(ms).toISOString()
      const sorted = [...steps].sort((a, b) => a.step_order - b.step_order)
      const open = (st: FlowStep) => st.status === 'running' || st.status === 'awaiting_human'
      const end = meta.at + sorted.length * 1_500
      return HttpResponse.json({
        flow: {
          flow_id: id,
          status: sorted.some((st) => st.status === 'awaiting_human')
            ? 'paused'
            : sorted.some((st) => st.status === 'failed')
              ? 'failed'
              : 'completed',
          root_agent_name: 'orchestrator',
          title: meta.title,
          metadata: { context_id: meta.sessionId },
          created_at: iso(meta.at),
          completed_at: sorted.some(open) ? null : iso(end),
        },
        steps: sorted.map((st, i) => ({
          ...st,
          id: `${id}-step-${i + 1}`,
          created_at: iso(meta.at + i * 1_500 + 100),
          completed_at: open(st) ? null : iso(meta.at + i * 1_500 + 1_300),
        })),
      })
    }),

    // GET /api/hitl/pending: a normal user's own rows, every user's for a superuser, oldest first, no owner field,
    // no paging (router/hitl.rs list_pending, hitl store.rs list_pending_for, cb3aaf0c). 500 is JSON (§2.1).
    http.get('/api/hitl/pending', () => {
      const denied = guard()
      if (denied) return denied
      seed(ctx)
      if (ctx.hasVariant?.('pending-fail'))
        return HttpResponse.json(
          { error: 'internal error', correlation_id: 'corr-5eed-pending' },
          { status: 500 },
        )
      if (ctx.hasVariant?.('pending-flaky')) {
        const n = ++pendingPolls
        if (n >= 2 && n <= 4)
          return HttpResponse.json(
            { error: 'internal error', correlation_id: `corr-5eed-flaky-${n}` },
            { status: 500 },
          )
      }
      const su = ctx.superuser?.() ?? true
      const own = [...chats.values()].flatMap((c) => c.hitl.filter((h) => h.status === 'pending'))
      const rest = standalonePending
        .filter((x) => x.row.status === 'pending' && (su || !x.othersOnly))
        .map((x) => x.row)
      return HttpResponse.json({
        data: [...own, ...rest].sort((p, q) => p.created_at.localeCompare(q.created_at)),
      })
    }),

    http.get('/api/hitl/:id', ({ params }) => {
      const denied = guard()
      if (denied) return denied
      const h = [...chats.values()].flatMap((c) => c.hitl).find((x) => x.id === String(params.id))
      return h ? HttpResponse.json(h) : text('not found', 404)
    }),

    http.post('/api/hitl/:id/resolve', async ({ params, request }) => {
      const denied = guard()
      if (denied) return denied
      const h = [...chats.values()].flatMap((c) => c.hitl).find((x) => x.id === String(params.id))
      if (!h) return text('not found', 404)
      if (h.status === 'expired' || h.status === 'canceled')
        return text(`this HITL request was ${h.status} before it was answered`, 409)
      if (h.status !== 'pending') return HttpResponse.json({ ...h, already_resolved: true })
      const body = (await request.json().catch(() => ({}))) as {
        answer?: unknown
        custom_answer?: unknown
        decision?: string
        scope?: string
        note?: unknown
        auth_action?: string
      }
      // Per-kind checks and messages as router/hitl.rs:358-383, 440-503.
      if (h.kind === 'tool_approval') {
        if (body.decision !== 'approve' && body.decision !== 'reject')
          return text('decision must be "approve" or "reject" for tool_approval', 400)
        if (body.scope !== undefined && body.scope !== 'once' && body.scope !== 'session')
          return text('scope must be "once" or "session"', 400)
      }
      if (h.kind === 'auth_required') {
        if (body.auth_action !== 'start' && body.auth_action !== 'confirm')
          return text('auth_action must be "start" or "confirm" for auth_required', 400)
        // start only records the click; the server returns the bare row (hitl.rs:472).
        if (body.auth_action === 'start') return HttpResponse.json(h)
      }
      let response: unknown
      if (h.kind === 'input_required') {
        const answered = structuredAnswer(h, body.answer, body.custom_answer)
        if (typeof answered === 'string') return text(answered, 400)
        response = answered
      } else if (h.kind === 'tool_approval') {
        // A coding agent's approval is answered once per call, so `session` is stored as `once`
        // (router/hitl.rs `tool_approval_scope`); an MCP tool's keeps the scope it was given.
        const scope = isCodingApproval(h.execution.origin, h.question)
          ? 'once'
          : (body.scope ?? 'once')
        response = {
          decision: body.decision,
          scope: body.decision === 'approve' ? scope : null,
          note: body.note ?? null,
        }
      } else {
        response = { auth_outcome: 'confirmed' }
      }
      h.status = body.decision === 'reject' ? 'rejected' : 'resolved'
      h.human_response = response
      h.resolved_at = iso(ctx.now())
      // The answer saved as a user row tagged with its request (router/hitl.rs resolve, hitl/mod.rs answer_text).
      // ponytail: typed answers only; the server also saves "authorized"/"denied" for auth_required.
      const answered = (response as { answer?: unknown; custom_answer?: unknown }) ?? {}
      const answerText = Array.isArray(answered.answer)
        ? [...answered.answer, ...(answered.custom_answer ? [answered.custom_answer] : [])].join(
            '\n',
          )
        : typeof answered.answer === 'string'
          ? answered.answer
          : ''
      if (answerText) {
        const c = [...chats.values()].find((x) => x.hitl.includes(h))!
        c.messages.push({
          ...msg(c.row.session_id, 'user', answerText, ctx.now()),
          metadata: { hitl_request_id: h.id },
        })
      }
      // The reconnect-refusal scenarios model an execution with no continuation to run.
      if (
        h.execution.origin === 'orchestrator' &&
        !String(fixedScenario ?? ctx.scenario() ?? '').startsWith('routed-reconnect')
      ) {
        // trigger_new_orchestrator_turn (hitl/mod.rs:1083-1200): a fresh turn with its own trace
        // runs now and saves its reply at Done, whether or not anyone reconnects (EN-10).
        const c = [...chats.values()].find((x) => x.hitl.includes(h))!
        const sc = fixedScenario ?? ctx.scenario()
        const traceId = newTrace()
        const answer = String(
          (response as { answer?: unknown }).answer ??
            (response as { decision?: unknown }).decision ??
            'that',
        )
        // routed-hitl-chained: the first answer makes the sub-agent ask again (a new orchestrator-origin
        // request for the same agent), with no orchestrator turn and so no reply yet.
        const chained =
          sc === 'routed-hitl-chained' &&
          c.hitl.filter((x) => x.execution.origin === 'orchestrator').length === 1
        const next = chained
          ? hitlRow(
              c.row.session_id,
              h.execution.agent_id ?? '',
              'input_required',
              null,
              ctx.now(),
              id('h'),
              'orchestrator',
            )
          : null
        const frames = routedFrames(
          ctx,
          next ? routedChainedContinuation(answer, next.id) : routedContinuation(answer),
          traceId,
        )
        if (next) {
          next.question = chainedQuestion(answer) as HitlDto['question']
          c.hitl.push(next)
        } else {
          flows.set(traceId, flowSteps(frames))
          flowMeta.set(traceId, { at: Date.now(), sessionId: c.row.session_id, title: null })
          persistRouted(ctx, c, frames, traceId)
        }
        h.resume_status = 'completed'
        continuations.set(h.id, {
          frames,
          truncated: sc === 'routed-hitl-truncated',
          expired: sc === 'routed-hitl-expired',
        })
      }
      // The server adds already_resolved to every successful answer.
      return HttpResponse.json({ ...h, already_resolved: false })
    }),

    http.post('/api/hitl/:id/cancel', ({ params }) => {
      const denied = guard()
      if (denied) return denied
      const h = [...chats.values()].flatMap((c) => c.hitl).find((x) => x.id === String(params.id))
      if (!h) return text('not found', 404)
      // Already canceled → 200 with already_canceled; any other decided status → 409 (hitl.rs:776-790).
      if (h.status === 'canceled') return HttpResponse.json({ ...h, already_canceled: true })
      if (h.status !== 'pending')
        return text(`this HITL request is already ${h.status}, not pending`, 409)
      h.status = 'canceled'
      h.resolved_at = iso(ctx.now())
      return HttpResponse.json(h)
    }),

    // POST /api/agents/{id}: the agent proxy, here only a harness agent's `tasks/cancel` (sessions/tasks.rs `handle`,
    // `cancel`): the Task `canceled`; a turn that already ended is -32002, a task this caller can't see -32001, both
    // HTTP 200. And `tasks/resubscribe` (`resubscribe`): the running turn's frames from now on, -32001 for one that
    // ended. Any other agent, or method, is left to the handlers after this one (the body is read from a clone).
    http.post('/api/agents/:id', async ({ params, request }) => {
      const agentId = String(params.id)
      if (![...chats.values()].some((c) => c.row.harness && c.row.agent_id === agentId))
        return undefined
      const body = (await request
        .clone()
        .json()
        .catch(() => null)) as {
        id?: unknown
        method?: unknown
        params?: { id?: unknown }
      } | null
      const method = body?.method
      const resubscribe = method === 'tasks/resubscribe' || method === 'SubscribeToTask'
      if (!body || (method !== 'tasks/cancel' && method !== 'CancelTask' && !resubscribe))
        return undefined
      if (!ctx.loggedIn()) return unauthorized()
      const rpcId = body.id ?? null
      const answer = (result: object) => HttpResponse.json({ jsonrpc: '2.0', id: rpcId, ...result })
      const taskId = typeof body.params?.id === 'string' ? body.params.id : ''
      if (!taskId) return answer({ error: { code: -32602, message: 'params.id is required' } })
      // A background phase is a task of its own: read from now on while it runs; cancelled, every subagent still at
      // work is stopped and it ends `stopped`.
      const bg = backgroundTasks.get(taskId)
      if (bg) {
        if (bg.agentId !== agentId || !own(bg.sessionId) || (resubscribe && !bg.live))
          return answer({ error: { code: -32001, message: `Task not found: ${taskId}` } })
        if (resubscribe) return bg.subscribers.subscribe()
        if (!bg.stopAll())
          return answer({ error: { code: -32002, message: `Task cannot be canceled: ${taskId}` } })
        return answer({
          result: {
            id: taskId,
            contextId: bg.sessionId,
            status: { state: 'TASK_STATE_WORKING', timestamp: iso(ctx.now()) },
          },
        })
      }
      const task = codingTasks.get(taskId)
      if (!task || task.agentId !== agentId || !own(task.sessionId) || (resubscribe && !task.live))
        return answer({ error: { code: -32001, message: `Task not found: ${taskId}` } })
      if (resubscribe) return task.subscribers.subscribe()
      // A turn that ended, or one already being cancelled, leaves nothing to cancel.
      if (!task.live || task.cancel.signal.aborted)
        return answer({ error: { code: -32002, message: `Task cannot be canceled: ${taskId}` } })
      // The server answers once the turn has wound down, as canceled.
      task.cancel.abort()
      task.end()
      return answer({
        result: {
          id: taskId,
          contextId: task.sessionId,
          status: { state: 'TASK_STATE_CANCELED', timestamp: iso(ctx.now()) },
        },
      })
    }),

    // POST /api/orchestrator/a2a: always SSE; JSON-RPC errors before any frame (a2a_dispatch.rs:122).
    http.post('/api/orchestrator/a2a', async ({ request }) => {
      if (!ctx.loggedIn()) return unauthorized()
      seed(ctx)
      const body = (await request.json().catch(() => ({}))) as {
        id?: unknown
        params?: {
          message?: { contextId?: string; parts?: { text?: string }[] }
          metadata?: Record<string, unknown>
        }
      }
      const meta = body.params?.metadata ?? {}
      const sessionId = String(meta.session_id ?? body.params?.message?.contextId ?? '')
      const resumeId =
        typeof meta.reconnect_after_hitl_id === 'string' ? meta.reconnect_after_hitl_id : null
      if (resumeId) {
        const c = [...chats.values()].find((x) => x.hitl.some((h) => h.id === resumeId))
        const h = c?.hitl.find((x) => x.id === resumeId)
        // a2a_dispatch.rs:280-314: InvalidRequest (400/-32602) for unknown or unresolved, Forbidden (403/-32605) for another user's.
        if (!c || !h) return rpcError(400, -32602, 'no such HITL request to reconnect to')
        if (c.row.user_id !== ctx.userId())
          return rpcError(403, -32605, 'not authorized to reconnect to this execution')
        if (h.status === 'pending')
          return rpcError(
            400,
            -32602,
            'this HITL request has not been resolved yet — nothing to reconnect to',
          )
        // Contract revision 2: a coding agent's request is answered where it waits, never reconnected to (as MAF's).
        if (h.execution.origin === 'coding_agent') {
          reconnects.push(h.id)
          return rpcError(400, -32602, 'reconnect is not available for this execution')
        }
        if (h.execution.origin === 'orchestrator') {
          reconnects.push(h.id)
          const sc = fixedScenario ?? ctx.scenario()
          if (sc === 'routed-reconnect-400')
            return rpcError(400, -32602, 'reconnect is not available for this execution')
          if (sc === 'routed-reconnect-403')
            return rpcError(403, -32605, 'not authorized to reconnect to this execution')
          const cont = continuations.get(h.id)
          // After BUFFER_TTL the server's watch() recreates a non-terminal buffer: a 200 stream that
          // stays open with no frames until the stale sweep, about an hour (continuation.rs:215-245, 313).
          if (!cont || cont.expired)
            return new Response(new ReadableStream<Uint8Array>({ start() {} }), {
              status: 200,
              headers: { 'Content-Type': 'text/event-stream' },
            })
          // A full buffer ends with the truncation marker, byte for byte (continuation.rs:46); the row is saved anyway.
          const frames: MockFrame[] = cont.truncated
            ? [...cont.frames.slice(0, 2), { raw: TRUNCATION_MARKER }]
            : cont.frames
          return sseResponse(frames.map((f) => ({ ...f, delayMs: f.delayMs ?? 10 })))
        }
        const answer =
          h.human_response && typeof h.human_response === 'object'
            ? JSON.stringify(
                (h.human_response as { answer?: unknown; decision?: unknown }).answer ??
                  (h.human_response as { decision?: unknown }).decision ??
                  '',
              )
            : '""'
        const reply =
          h.status === 'rejected'
            ? 'Understood, I won’t run that tool.'
            : `Thanks. Continuing with ${answer}.`
        const frames: MockFrame[] = [
          { data: status('TASK_STATE_WORKING') },
          { data: artifact(reply, { lastChunk: true }), delayMs: 20 },
          { data: status('TASK_STATE_COMPLETED') },
        ]
        // §3.3: the server saves the resumed reply (persist_resume_reply), with no usage or trace id.
        return sseResponse(frames, {
          onDone: () => {
            h.resume_status = 'completed'
            c.messages.push(msg(c.row.session_id, 'assistant', reply, ctx.now()))
          },
        })
      }
      const agentId = typeof meta.agent_id === 'string' ? meta.agent_id : null
      const text0 = (body.params?.message?.parts ?? []).map((p) => p.text ?? '').join('')
      if (!text0.trim()) return rpcError(400, -32602, 'message has no text')
      // No agent_id (or "orchestrator"): the ReAct orchestrator (a2a_dispatch.rs:199, 584-592).
      if (!agentId || agentId === 'orchestrator') return routedDispatch(sessionId, text0)
      // The user's own harness agent, under one of their coding sessions: a parked agent is no obstacle.
      const coding = codingChat(String(body.params?.message?.contextId ?? sessionId), agentId)
      if (coding) return codingDispatch(coding, text0, typeof meta.session_id === 'string', body.id)
      // resolve_agent filters on status = 'running' (a2a_dispatch.rs:1067-1074): a stopped agent is AgentNotFound too.
      const agent = ctx.agents().find((a) => (a.id === agentId || a.name === agentId) && a.running)
      if (!agent) return rpcError(404, -32604, `agent '${agentId}' not found or not running`)
      const picked = fixedScenario ?? ctx.scenario()
      const scenario =
        picked && !isRoutedScenario(picked) && !isCodingScenario(picked) ? picked : 'direct-steps'
      const c = chats.get(sessionId)
      if (HITL_SCENARIOS[scenario] && c) {
        const hitlFrame = CHAT_SCENARIOS[scenario].find((f) =>
          JSON.stringify(f.data).includes('"hitl"'),
        )
        const part = (
          hitlFrame?.data as {
            statusUpdate?: {
              status?: {
                message?: {
                  parts?: {
                    data?: { id?: string; kind?: HitlKind; question?: HitlDto['question'] }
                  }[]
                }
              }
            }
          }
        )?.statusUpdate?.status?.message?.parts?.[0]?.data
        const req = hitlRow(
          sessionId,
          agent.id,
          part?.kind ?? 'input_required',
          part?.question ?? null,
          ctx.now(),
          id('h'),
        )
        c.hitl.push(req)
        const frames = CHAT_SCENARIOS[scenario].map((f) =>
          f === hitlFrame
            ? { data: status('TASK_STATE_WORKING', [{ data: { ...part, id: req.id } }]) }
            : f,
        )
        return sseResponse(withTrace(ctx, frames))
      }
      const script =
        picked === 'failed' && failureText ? failedWith(failureText) : CHAT_SCENARIOS[scenario]
      return sseResponse(
        withTrace(
          ctx,
          script.map((f, i) => (i === 0 ? f : { ...f, delayMs: f.delayMs ?? 15 })),
        ),
      )
    }),
  ]
}
