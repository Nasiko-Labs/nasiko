/**
 * Following a coding session's background phase (`background.ts`): its task read through `tasks/resubscribe` on the
 * agent proxy, as a running turn is reattached (`turnResume.ts` `reattach`), from the moment this page subscribes. It is
 * not a turn: it holds no chat lock and never blocks the composer (a message sent meanwhile hands the session over, and
 * the phase ends `handed_over`). Read while the session's page is open; a page that comes back follows it again, and
 * what it missed is in history (the launching reply's subagents, each saved cycle).
 *
 * State is a vanilla zustand store of immutable snapshots, by session, written outside React; a render reads it with
 * `useBackgroundFollows`. Forgotten with the rest of the chat state on sign-out (`clearChatRegistry`).
 */
import { useStore } from 'zustand'
import { createStore } from 'zustand/vanilla'
import { readSse } from '@nasiko/data-access/sse'
import { subagentOf } from '../codingEvents'
import { tuning } from '../tuning'
import { agentTuning } from './agentTuning'
import { backgroundOver, emptyBackground, foldBackground, type BackgroundState } from './background'

/** How far a follow has got. `detached`: this page let it go (left the session); `lost`: its read failed or was cut. */
export type FollowPhase = 'joining' | 'following' | 'ended' | 'detached' | 'lost'

export interface Follow {
  taskId: string
  sessionId: string
  /** The user's harness agent: the proxy `tasks/resubscribe` and `tasks/cancel` go through. */
  agentId: string
  /** The user message of the turn that launched it, when known (a reload knows its reply instead). */
  userMessageId: string | null
  phase: FollowPhase
  state: BackgroundState
  /**
   * Reads that failed in a row: the next one waits longer. Only a read that brought news (a frame past the last `seq`
   * seen) or stayed open long enough (`BACKGROUND_RETRY_MAX_MS`) starts the count again.
   */
  failures: number
  /** When the read now open opened, on this tab's clock. */
  openedAt: number | null
  /** When the last read ended, on this tab's clock. */
  settledAt: number | null
  /** Stop all was asked (`tasks/cancel`): it stays asked until the phase's own frames say the agents stopped. */
  stopAsked: boolean
  /**
   * Reads in a row the server answered with no such task (`-32001`) before any terminal frame: the phase may not be
   * readable here yet (it starts on another replica, or after its turn named it), so it is read again, a few times.
   */
  gone: number
}

export interface FollowDeps {
  /** `tasks/resubscribe {id}` to the agent proxy: the phase's frames from now on, or a JSON-RPC error. */
  resubscribe(agentId: string, taskId: string, signal: AbortSignal): Promise<Response>
  /** `tasks/cancel {id}` to the agent proxy: stops every subagent still at work; the phase then ends `stopped`. */
  cancel(agentId: string, taskId: string): Promise<unknown>
  /**
   * What the server saved changed (a subagent ended, a request was asked, a cycle was saved, the phase ended): read
   * history again. Never for a lost read: a dropped stream saved nothing.
   */
  refresh(sessionId: string): void
  now(): number
}

export interface FollowTarget {
  sessionId: string
  agentId: string
  taskId: string
  userMessageId?: string | null
}

interface Store {
  /** Each session's follows, oldest first; one array per session, replaced on change. */
  bySession: Record<string, readonly Follow[]>
}

const store = createStore<Store>(() => ({ bySession: {} }))
const controllers = new Map<string, AbortController>()
/**
 * Each task's read now, by a run id from one counter that is never reset (not even by `clearBackgroundFollows`): a read
 * that is no longer its task's own, however old, stops writing.
 */
const runs = new Map<string, number>()
let lastRun = 0

const followOf = (taskId: string): Follow | undefined => {
  for (const list of Object.values(store.getState().bySession)) {
    const found = list.find((f) => f.taskId === taskId)
    if (found) return found
  }
  return undefined
}

function write(next: Follow) {
  store.setState((s) => {
    const list = s.bySession[next.sessionId] ?? []
    const i = list.findIndex((f) => f.taskId === next.taskId)
    const updated = i < 0 ? [...list, next] : list.map((f, j) => (j === i ? next : f))
    return { bySession: { ...s.bySession, [next.sessionId]: updated } }
  })
}

const update = (taskId: string, change: (f: Follow) => Follow) => {
  const f = followOf(taskId)
  if (f) write(change(f))
}

/** Whether this tab reads the phase now (or is about to). */
export const isFollowing = (f: Pick<Follow, 'phase'>) =>
  f.phase === 'joining' || f.phase === 'following'

/** How long a lost read waits before it is tried again: doubling, capped. */
export const retryAfterMs = (failures: number) =>
  Math.min(
    agentTuning.BACKGROUND_RETRY_MAX_MS,
    agentTuning.BACKGROUND_RETRY_MS * 2 ** Math.max(0, failures - 1),
  )

/**
 * Follow `target`'s background phase, once at a time: a phase already read (or ended) is left alone, and so is one whose
 * read was lost (`retryBackground` reads that again, once its wait is over); one this page let go is read again (the
 * store keeps what was folded so far).
 */
export function followBackground(deps: FollowDeps, target: FollowTarget): void {
  start(deps, target, false)
}

/** Read a phase whose read was lost again (its wait is over), or follow it as `followBackground` does. */
export function retryBackground(deps: FollowDeps, target: FollowTarget): void {
  start(deps, target, true)
}

function start(deps: FollowDeps, target: FollowTarget, retry: boolean): void {
  const known = followOf(target.taskId)
  if (
    known &&
    (isFollowing(known) || known.phase === 'ended' || (known.phase === 'lost' && !retry))
  ) {
    if (!known.userMessageId && target.userMessageId)
      write({ ...known, userMessageId: target.userMessageId })
    return
  }
  const run = ++lastRun
  runs.set(target.taskId, run)
  const ctrl = new AbortController()
  controllers.get(target.taskId)?.abort()
  controllers.set(target.taskId, ctrl)
  write({
    taskId: target.taskId,
    sessionId: target.sessionId,
    agentId: target.agentId,
    userMessageId: target.userMessageId ?? known?.userMessageId ?? null,
    phase: 'joining',
    state: known?.state ?? emptyBackground(),
    failures: known?.failures ?? 0,
    openedAt: null,
    settledAt: null,
    stopAsked: known?.stopAsked ?? false,
    gone: known?.gone ?? 0,
  })
  void read(deps, target, run, ctrl.signal)
}

const current = (taskId: string, run: number) => runs.get(taskId) === run

/** The phase's stream, or what there is to say instead: it ended before this read, or the read failed. */
async function join(
  deps: FollowDeps,
  target: FollowTarget,
  signal: AbortSignal,
): Promise<Response | 'over' | 'failed'> {
  for (let attempt = 0; ; attempt++) {
    const res = await deps.resubscribe(target.agentId, target.taskId, signal)
    if (!res.ok) {
      void res.body?.cancel().catch(() => undefined)
      return 'failed'
    }
    if (!res.headers.get('content-type')?.includes('application/json')) return res
    const answer = (await res.json().catch(() => null)) as {
      error?: { code?: unknown; data?: { retryable?: unknown } }
    } | null
    // `-32001`: no such task here any more, so the phase is over and history has what it left.
    if (answer?.error?.code === -32001) return 'over'
    if (answer?.error?.data?.retryable !== true || attempt >= tuning.REATTACH_RETRIES)
      return 'failed'
    await pause(tuning.REATTACH_RETRY_MS, signal)
    if (signal.aborted) return 'failed'
  }
}

/** Wait `ms`, or less when `signal` aborts first. */
const pause = (ms: number, signal: AbortSignal) =>
  new Promise<void>((resolve) => {
    const done = () => {
      clearTimeout(timer)
      signal.removeEventListener('abort', done)
      resolve()
    }
    const timer = setTimeout(done, ms)
    signal.addEventListener('abort', done, { once: true })
  })

/**
 * What in a batch of frames is news the server saved (a request asked, a subagent ended, a cycle saved as a message):
 * history is read again for it.
 */
function savedNews(before: BackgroundState, after: BackgroundState): boolean {
  if (after.turn.request?.id && after.turn.request.id !== before.turn.request?.id) return true
  const savedCycles = (s: BackgroundState) => s.cycles.filter((c) => c.messageId).length
  if (savedCycles(after) > savedCycles(before)) return true
  return after.subagents.subagentOrder.some(
    (id) =>
      subagentOf(after.subagents, id)?.state === 'idle' &&
      subagentOf(before.subagents, id)?.state !== 'idle',
  )
}

/**
 * The count of failed reads once this one ended: none when the phase is over; one again when it stayed open long enough
 * to be no flap; else one more.
 */
const failuresAfter = (f: Follow, phase: FollowPhase, now: number): number => {
  if (phase === 'ended') return 0
  if (phase === 'detached') return f.failures
  const lasted = f.openedAt !== null && now - f.openedAt >= agentTuning.BACKGROUND_RETRY_MAX_MS
  return lasted ? 1 : f.failures + 1
}

async function read(deps: FollowDeps, target: FollowTarget, run: number, signal: AbortSignal) {
  /** The read is over: `phase` it is; `gone`, the server said no such task (`-32001`). */
  const settle = (phase: FollowPhase, gone = false) => {
    if (!current(target.taskId, run)) return
    controllers.delete(target.taskId)
    const now = deps.now()
    update(target.taskId, (f) => ({
      ...f,
      phase,
      failures: failuresAfter(f, phase, now),
      openedAt: null,
      settledAt: now,
      stopAsked: phase === 'ended' ? false : f.stopAsked,
      gone: gone ? f.gone + 1 : f.gone,
    }))
    // An end is news history holds, and so is a task the server no longer knows (the session's word may have changed);
    // a dropped or let-go read saved nothing.
    if (phase === 'ended' || gone) deps.refresh(target.sessionId)
  }
  let res: Response | 'over' | 'failed'
  try {
    res = await join(deps, target, signal)
  } catch {
    return settle(signal.aborted ? 'detached' : 'lost')
  }
  if (res === 'over') {
    // No such task. Over, as far as this read can tell; but one the session or a turn still names is read again, later,
    // a few times (the retry is `useBackground.ts`'s, while they name it), and only then left ended.
    const gone = (followOf(target.taskId)?.gone ?? 0) + 1
    return settle(gone >= agentTuning.BACKGROUND_GONE_READS ? 'ended' : 'lost', true)
  }
  if (res === 'failed') return settle(signal.aborted ? 'detached' : 'lost')
  if (!current(target.taskId, run)) {
    void res.body?.cancel().catch(() => undefined)
    return
  }
  update(target.taskId, (f) => ({ ...f, phase: 'following', openedAt: deps.now(), gone: 0 }))
  try {
    await readSse(
      res,
      (events) => {
        if (!current(target.taskId, run)) return
        const f = followOf(target.taskId)
        if (!f) return
        const state = events.reduce(foldBackground, f.state)
        // News past what was seen (a later `seq`) counts the read as working; a replay of the same never does.
        const news = state.lastSeq > f.state.lastSeq
        write({ ...f, state, failures: news ? 0 : f.failures })
        if (savedNews(f.state, state)) deps.refresh(target.sessionId)
      },
      { signal, maxEventChars: tuning.MAX_EVENT_CHARS },
    )
  } catch {
    return settle(signal.aborted ? 'detached' : 'lost')
  }
  const over = backgroundOver(followOf(target.taskId)?.state ?? emptyBackground())
  settle(over ? 'ended' : 'lost')
}

/** This page leaves the session: stop reading its phase (what was folded stays, for a page that comes back). */
export function releaseBackground(taskId: string): void {
  const ctrl = controllers.get(taskId)
  if (!ctrl) return
  runs.delete(taskId)
  controllers.delete(taskId)
  ctrl.abort()
  update(taskId, (f) => (isFollowing(f) ? { ...f, phase: 'detached', openedAt: null } : f))
}

/**
 * This page leaves the session: stop reading every phase of it, and forget those that ended (history holds all they
 * folded), so the store keeps only what a page coming back may go on from.
 */
export function releaseSessionBackground(sessionId: string): void {
  const follows = store.getState().bySession[sessionId] ?? []
  for (const f of follows) releaseBackground(f.taskId)
  const kept = follows.filter((f) => f.phase !== 'ended')
  if (kept.length === follows.length) return
  store.setState((s) => {
    const bySession = { ...s.bySession }
    if (kept.length)
      bySession[sessionId] = (bySession[sessionId] ?? []).filter((f) => f.phase !== 'ended')
    else delete bySession[sessionId]
    return { bySession }
  })
}

/**
 * Stop every subagent still at work (`tasks/cancel` on the phase's task). Asked: the phase's own frames then say each one
 * stopped, and it ends `stopped`. Over: nothing was left to stop. A failure is the request's.
 */
export async function stopBackgroundAgents(
  deps: Pick<FollowDeps, 'cancel'>,
  f: Pick<Follow, 'agentId' | 'taskId'>,
): Promise<'asked' | 'over' | 'failed'> {
  const answer = await askToStop(deps, f)
  // Asked (or nothing left to ask): Stop all stays pressed until the phase says so, never asked twice.
  if (answer !== 'failed') update(f.taskId, (x) => ({ ...x, stopAsked: true }))
  return answer
}

async function askToStop(
  deps: Pick<FollowDeps, 'cancel'>,
  f: Pick<Follow, 'agentId' | 'taskId'>,
): Promise<'asked' | 'over' | 'failed'> {
  try {
    const answer = (await deps.cancel(f.agentId, f.taskId)) as { error?: { code?: unknown } } | null
    const code = answer?.error?.code
    if (code === -32001 || code === -32002) return 'over'
    return answer?.error ? 'failed' : 'asked'
  } catch {
    return 'failed'
  }
}

const NONE: readonly Follow[] = []

/** The session's followed phases (an immutable snapshot, re-rendering when one changes). */
export const useBackgroundFollows = (sessionId: string): readonly Follow[] =>
  useStore(store, (s) => s.bySession[sessionId] ?? NONE)

/** Forget every phase and stop reading: sign-out, or another account. */
export function clearBackgroundFollows(): void {
  for (const ctrl of controllers.values()) ctrl.abort()
  controllers.clear()
  // The run ids go, the counter stays: a read from before the clear can never match a new one.
  runs.clear()
  store.setState({ bySession: {} }, true)
}
