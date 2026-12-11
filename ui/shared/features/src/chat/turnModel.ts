/**
 * History pages + the live registry turn → the turns the transcript renders (plan §5, EN14).
 *
 *   pages (newest first, from useInfiniteQuery) ─► dedupe by id ─► sort by time ─► group
 *     each user row opens a turn (one sent while a turn worked, steered, joins that turn);
 *     assistant rows attach to the turn before them;
 *     rows before the first user row (a page that starts mid-turn) form a boundary turn;
 *     requests attach to the turn whose user row is the latest one at or before them.
 *   live turn ─► attached to its user row once history has it (a resume: to the last turn from that row on,
 *     `ownTurn`); dropped once history holds
 *     its saved reply (persisted wins; a routed or coding turn once the registry forgets it); otherwise appended as
 *     a pending turn.
 */
import { cycleTag, type CycleTag } from './coding/background'
import { codingAgentOf } from './recorded'
import { tuning } from './tuning'
import type { ChatMessage, HitlDto, MessagesPage } from './types'

export interface LiveRef {
  /** Set once the user row is saved. */
  userMessageId?: string
  userText: string
  finalized: boolean
  /** Routed turns stay attached until the registry settles them on their own reply (v1b §5.4). */
  chatMode?: 'direct' | 'routed'
  /**
   * A coding session's turn stays attached until the registry forgets it: the server saves its reply, possibly after
   * the stream ended, and a failed one keeps its notice beside that reply (`replySaved` says what history holds).
   */
  coding?: boolean
  /** Set on a resume: the request whose answer it continues. */
  resumedRequestId?: string
}

export interface DisplayTurn<L extends LiveRef = LiveRef> {
  key: string
  user: ChatMessage | null
  replies: ChatMessage[]
  requests: HitlDto[]
  live?: L
  /** Orphan rows from before the oldest loaded user message ("Earlier messages"). */
  boundary?: true
  /**
   * A message a coding agent wrote on its own while its subagents worked (`coding/background.ts` `cycleTag`): a turn of
   * its own, with no user row, whose one reply is that message. It is never another turn's reply.
   */
  cycle?: CycleTag
  /** User rows sent while the turn worked (`metadata.coding_agent.steered`): part of it, never turns of their own. */
  steered?: ChatMessage[]
}

/**
 * Server timestamps carry 0-9 fractional digits (`…:00Z`, `…:00.5Z`, `…:00.123456Z`), which
 * don't sort as strings; compare instants, then put the user row first (an imported coding-agent
 * turn can save its question and reply at the same instant), then ids.
 */
const at = (iso: string) => Date.parse(iso) || 0
const userFirst = (m: ChatMessage) => (m.role === 'user' ? 0 : 1)
const byTime = (a: ChatMessage, b: ChatMessage) =>
  at(a.timestamp) - at(b.timestamp) || userFirst(a) - userFirst(b) || a.id.localeCompare(b.id)

export function mergeTurns<L extends LiveRef>(
  pages: readonly MessagesPage[],
  live?: L,
): DisplayTurn<L>[] {
  const seen = new Map<string, ChatMessage>()
  const requests = new Map<string, HitlDto>()
  for (const p of pages) {
    for (const m of p.data) if (m.role !== 'system') seen.set(m.id, m)
    for (const h of p.hitl) requests.set(h.id, h)
  }
  // An answer the server saved as a user row (router/hitl.rs resolve) shows on its request's card;
  // as a row it would open a turn of its own and split the paused turn in two (NAS-1540).
  const rows = [...seen.values()]
    .filter((m) => !requests.has(String(m.metadata?.hitl_request_id)))
    .sort(byTime)
  const turns: DisplayTurn<L>[] = []
  /** The turn a reply joins: the latest one that isn't an agent's own message. */
  let home: DisplayTurn<L> | undefined
  for (const m of rows) {
    const cycle = cycleTag(m)
    if (cycle) {
      turns.push({ key: `cycle-${m.id}`, user: null, replies: [m], requests: [], cycle })
      continue
    }
    if (m.role === 'user' && codingAgentOf(m.metadata)?.steered) {
      // Never a turn of its own: on a page that starts mid-turn, it joins the "Earlier messages" turn.
      if (!home) {
        home = { key: `boundary-${m.id}`, user: null, replies: [], requests: [], boundary: true }
        turns.push(home)
      }
      ;(home.steered ??= []).push(m)
      continue
    }
    if (m.role === 'user') {
      home = { key: m.id, user: m, replies: [], requests: [] }
      turns.push(home)
    } else if (home) home.replies.push(m)
    else {
      home = { key: `boundary-${m.id}`, user: null, replies: [m], requests: [], boundary: true }
      turns.push(home)
    }
  }
  const reqs = [...requests.values()].sort((a, b) => at(a.created_at) - at(b.created_at))
  for (const r of reqs) {
    let target: DisplayTurn<L> | undefined
    for (const t of turns) if (t.user && at(t.user.timestamp) <= at(r.created_at)) target = t
    // Never an agent's own message: its turn shows no requests.
    ;(target ?? turns.findLast((t) => !t.cycle))?.requests.push(r)
  }
  if (!live) return turns
  const own = ownTurn(turns, live)
  if (own) {
    // A routed attempt's own reply is matched by trace id, not by "any reply" (a rerun or resume
    // has older replies): the registry forgets it once settled, so keep it until then.
    if (live.chatMode === 'routed' || live.coding || !(live.finalized && own.replies.length))
      own.live = live
    return turns
  }
  turns.push({
    key: `live-${live.userMessageId ?? 'pending'}`,
    user: null,
    replies: [],
    requests: [],
    live,
  })
  return turns
}

/**
 * Whether history holds a reply with this text: a coding turn's reply is the server's to save, as the text the turn
 * streamed (`coding/turn.rs`), so the saved row is told by its content (as `replyExists` and the server's own dedup do).
 */
export const replySaved = (
  text: string,
  replies: readonly Pick<ChatMessage, 'role' | 'content'>[],
): boolean => {
  const want = text.trim()
  return !!want && replies.some((m) => m.role === 'assistant' && m.content.trim() === want)
}

/**
 * The history turn a live turn belongs to: its user row's. A resume's is the last turn from that row on: the server
 * saves each answer as a user row (router/hitl.rs resolve), which opens a turn, and what the continuation raises
 * or replies is saved after it (NAS-1540: on the row's own turn, a request it raised again showed twice).
 */
export function ownTurn<T extends Pick<DisplayTurn, 'user' | 'cycle'>>(
  turns: readonly T[],
  live: LiveRef | undefined,
): T | undefined {
  const i = live?.userMessageId ? turns.findIndex((t) => t.user?.id === live.userMessageId) : -1
  if (i < 0) return undefined
  // A resume's is the person's newest turn: a message the agent wrote on its own after it is none of theirs.
  return live?.resumedRequestId ? turns.findLast((t) => !t.cycle) : turns[i]
}

export type ReplyStatus = 'checking' | 'unconfirmed' | null

/**
 * Whether the newest turn is still waiting for a reply that nothing in this tab is producing
 * (plan §6.7). `checking` inside the window, `unconfirmed` after it, null when answered,
 * live, paused on a pending request, or closed by a canceled/expired request. `endedAt`: a coding session says no turn
 * runs and its last one ended then (`GET /api/sessions/{id}`: `running_turn_id` null, `last_turn_at`); at or after the
 * newest message, its turn is over and no reply is on its way, so `unconfirmed` at once.
 */
// quirk: §10.1 — a reply the client failed to save is gone; this note is how the user finds out.
export function replyStatus(
  turns: readonly DisplayTurn[],
  now: number,
  windowMs: number,
  endedAt?: number,
): ReplyStatus {
  // The person's newest turn: a message the agent wrote on its own after it is no reply to it.
  const last = turns.findLast((t) => !t.cycle)
  if (!last?.user || last.live || last.replies.length) return null
  const { user } = last
  const after = last.requests.filter((r) => at(r.created_at) >= at(user.timestamp))
  if (after.some((r) => r.status === 'pending')) return null
  const newest = after[after.length - 1]
  if (newest && (newest.status === 'canceled' || newest.status === 'expired')) return null
  // The server gave up resuming it (hitl resume_status): no reply is coming, so no checking wait.
  if (
    newest &&
    (newest.resume_status === 'failed' ||
      newest.resume_status === 'skipped' ||
      newest.resume_status === 'agent_lost_task')
  )
    return 'unconfirmed'
  // The coding session's own word: its last turn ended after this message, with nothing saved for it.
  if (endedAt !== undefined && endedAt >= at(last.user.timestamp)) return 'unconfirmed'
  // A resolved (or rejected) request resumes the agent and the server saves its reply;
  // the clock starts at resolution.
  const since = Date.parse(newest?.resolved_at ?? last.user.timestamp)
  return now - since < windowMs ? 'checking' : 'unconfirmed'
}

/**
 * A routed turn whose request was answered, with no reply saved after it (ship review D3). The
 * server's continuation may still save one: delivery retries keep `resume_status` at
 * `not_started` (hitl/mod.rs MAX_RESUME_ATTEMPTS, each up to the 300 s agent timeout), and a
 * delivered answer then runs the orchestrator's turn. Recovery is Refresh status only: Run again
 * would repeat the approved step. `mayArrive` holds the composer while a reply can still land.
 *
 * `seenEnded`: this tab saw the attempt end with nothing to save, so nothing is coming.
 * `firstSeen(id, now)`: when this tab first saw the answer, so a client clock behind the
 * server's `resolved_at` can't stretch the wait.
 */
export function answeredResume(
  turn: DisplayTurn | undefined,
  now: number,
  opts: { seenEnded: boolean; firstSeen(id: string, now: number): number },
): { mayArrive: boolean; agentLostTask?: true } | null {
  if (!turn?.user || turn.replies.length || turn.requests.some((r) => r.status === 'pending'))
    return null
  const answered = turn.requests.filter((r) => r.status === 'resolved' || r.status === 'rejected')
  if (!answered.length) return null
  // Only the newest answer can still reply: an older one's continuation already ran (it asked again).
  const r = answered.reduce((a, b) => (at(b.created_at) >= at(a.created_at) ? b : a))
  // `agent_lost_task`: the agent no longer held the paused task, so the answer reached nothing and
  // no reply is coming. It is safe to ask again (nothing ran), unlike an unknown outcome.
  if (r.resume_status === 'agent_lost_task') return { mayArrive: false, agentLostTask: true }
  // `completed` is set when delivery succeeds, anywhere in the retry window, before the
  // orchestrator's turn runs: it gets the whole window too (hitl/mod.rs, cb3aaf0c).
  const wait =
    r.resume_status === 'not_started' || r.resume_status === 'completed'
      ? tuning.RESUME_DELIVERY_MS
      : r.resume_status === 'delivery_outcome_unknown'
        ? tuning.LOST_REPLY_AFTER_MS
        : 0
  const resolved = Date.parse(r.resolved_at ?? '')
  const mayArrive =
    !opts.seenEnded &&
    wait > 0 &&
    !Number.isNaN(resolved) &&
    now - Math.min(resolved, opts.firstSeen(r.id, now)) < wait
  return { mayArrive }
}

/** When this tab first saw each routed request answered (D3): bounds the wait under clock skew. */
const answersSeen = new Map<string, number>()
const ANSWERS_SEEN_MAX = 100
export function firstSeenAnswer(id: string, now: number): number {
  const known = answersSeen.get(id)
  if (known !== undefined) return known
  answersSeen.set(id, now)
  if (answersSeen.size > ANSWERS_SEEN_MAX) {
    const oldest = answersSeen.keys().next().value
    if (oldest !== undefined) answersSeen.delete(oldest)
  }
  return now
}

/** User switch and tests: forget what this tab saw. */
export function clearAnswersSeen() {
  answersSeen.clear()
}
