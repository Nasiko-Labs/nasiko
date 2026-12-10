/**
 * Live turns, outside React (plan §6.1-§6.2, EN1-EN4). A page subscribes; leaving the page never
 * stops a turn. One live turn per chat, guarded across tabs by a Web Lock.
 *
 *   send ─ lock ─► creating ─► saving_user ─► waiting ─► streaming ──EOF──► finalize (once)
 *                                   │             │          │                ├─ saved   → done
 *                                   │             │          │                ├─ pause   → paused
 *                                   │             │          │                ├─ no text → no_reply  (execution unknown)
 *                                   │             │          │                └─ save failed → unsaved
 *                                   │             │          ├─ Stop receiving → finalize(stopped)  (execution unknown)
 *                                   │             │          ├─ idle > STREAM_IDLE_MS → notice only, read continues
 *                                   ▼             ▼          └─ error → error (certainty decides Run again)
 *                                 error         error
 *   abort (delete, user switch) → aborted, nothing saved
 *
 * Routed turns (v1b §5.4) share the pipeline up to the stream and then follow `stepRouted`, the
 * per-attempt state table: the server saves their reply, so the client never does, and history
 * decides when the turn is settled (`reconcile`; the page's decisions are the pure `reconcile.ts`).
 *
 * This file is the public registry and re-exports the types; the parts: `turnMachine.ts` (types, the pure
 * state table), `turnCore.ts` (shared state, the store, locks, the start claim), `turnSend.ts` (send, the
 * direct stream and save, Run again, Save again), `turnResume.ts` and `turnRouted.ts`.
 */
import type { Step } from './a2aReducer'
import { createCore } from './turnCore'
import { tuning } from './tuning'
import {
  endOf,
  isLivePhase,
  stepsOf,
  type ChatDeps,
  type LiveTurn,
  type TurnEnd,
} from './turnMachine'
import { createResume } from './turnResume'
import { createRouted } from './turnRouted'
import { createSend } from './turnSend'

export * from './turnMachine'

export function createTurnRegistry(deps: ChatDeps) {
  const core = createCore(deps)
  const { turns, store, controllers, unknown, transcripts, directEnds, capped, capTimers } = core
  const { pendingResume, abortCount, reconnected, reruns, endListeners, update, notify, release } =
    core
  const routed = createRouted(core)
  const sending = createSend(core, routed)
  const { resume, reattach } = createResume(core, sending.stream)

  /**
   * Cancel a coding turn's task, then close its stream (`ctrl`). The stream usually ends first, with the turn's
   * `canceled` frame; closing it after that is a no-op.
   */
  function cancelThenClose(
    cancelTask: NonNullable<ChatDeps['cancelTask']>,
    agentId: string,
    taskId: string,
    ctrl: AbortController,
  ) {
    const deadline = new AbortController()
    let closed = false
    const close = () => {
      if (closed) return
      closed = true
      clearTimeout(timer)
      ctrl.abort()
    }
    const timer = setTimeout(() => {
      deadline.abort()
      close()
    }, tuning.CANCEL_TASK_TIMEOUT_MS)
    void cancelTask(agentId, taskId, deadline.signal).then(close, (err: unknown) => {
      core.expired(err)
      deps.warn?.('chat: could not cancel the coding turn; stopped reading it', { taskId })
      close()
    })
  }

  /**
   * Stop on a coding turn whose stream hasn't named its task yet (the server mints it, and the first frame carries it):
   * keep reading until a frame does, then cancel that task. When the stream ends without one, or none comes within
   * CANCEL_TASK_TIMEOUT_MS, cancel the task the session says runs now (`runningTask`) instead. A turn refused before it
   * ran, aborted (delete, sign-out) or replaced cancels nothing.
   */
  function cancelOnceNamed(
    cancelTask: NonNullable<ChatDeps['cancelTask']>,
    sessionId: string,
    turnId: string,
    agentId: string,
    ctrl: AbortController,
  ) {
    const generation = core.generation
    let waiting = true
    const stopWaiting = () => {
      waiting = false
      clearTimeout(timer)
      unsubscribe()
    }
    /** The session's own record of its running turn, cancelled; without one there is nothing left to stop. */
    const fromSession = () => {
      const deadline = new AbortController()
      const giveUp = setTimeout(() => deadline.abort(), tuning.CANCEL_TASK_TIMEOUT_MS)
      const read = deps.runningTask?.(sessionId, deadline.signal) ?? Promise.resolve(null)
      void read
        .then(
          (taskId) => {
            if (generation !== core.generation) return
            if (taskId) cancelThenClose(cancelTask, agentId, taskId, ctrl)
            else ctrl.abort()
          },
          (err: unknown) => {
            core.expired(err)
            deps.warn?.('chat: could not find the coding turn to cancel; stopped reading it', {
              sessionId,
            })
            ctrl.abort()
          },
        )
        .finally(() => clearTimeout(giveUp))
    }
    const check = () => {
      if (!waiting) return
      const t = turns.get(sessionId)
      if (!t || t.id !== turnId || t.phase === 'aborted' || generation !== core.generation)
        return stopWaiting()
      if (t.state.taskId) {
        stopWaiting()
        cancelThenClose(cancelTask, agentId, t.state.taskId, ctrl)
        return
      }
      if (isLivePhase(t.phase)) return
      stopWaiting()
      // Refused before it ran: the session's running turn, if any, is someone else's (another tab's).
      if (t.phase === 'error' && t.error?.certainty !== 'unknown') return
      fromSession()
    }
    const unsubscribe = store.subscribe(check)
    const timer = setTimeout(() => {
      if (!waiting) return
      stopWaiting()
      fromSession()
    }, tuning.CANCEL_TASK_TIMEOUT_MS)
    check()
  }

  const registry = {
    get: (sessionId: string): LiveTurn | undefined => turns.get(sessionId),

    /** Renders select from this store's immutable state (`useLiveTurn`); effects and tests use the methods. */
    store,

    subscribe: (listener: () => void) => store.subscribe(listener),

    isExecutionUnknown: (sessionId: string) => unknown.has(sessionId),
    clearExecutionUnknown(sessionId: string) {
      unknown.delete(sessionId)
      notify()
    },

    /** Start a turn. Throws ChatError for failures that happen before anything is dispatched. */
    send: sending.send,
    /**
     * After a request is answered: stream the resumed reply into the same turn. One active
     * resume per request id; the server saves the reply, so this never POSTs a message.
     */
    resume,
    /**
     * A coding turn already running when the page loaded (`running_turn_id`): read it from now on into this chat's
     * turn (`tasks/resubscribe`). The server saves its reply, so this never POSTs a message.
     */
    reattach,
    /** Re-dispatch the same message without a new user row. The UI confirms first when needed. */
    runAgain: sending.runAgain,
    /** Save again after a failed assistant save. Unknown outcomes check history first (EN7). */
    saveAgain: sending.saveAgain,

    /**
     * Stop receiving (direct chats only; the UI hides it elsewhere). Saves the partial once. A coding turn runs on
     * after its stream closes, so its task is cancelled first (`tasks/cancel`), and the stream is closed once the server
     * answers, the cancel fails, or CANCEL_TASK_TIMEOUT_MS passes: whatever happens to the cancel, the turn ends. Before
     * its first frame the task has no id here yet: the stream is read until one names it (`cancelOnceNamed`).
     */
    // quirk: §10.3 — no cancel endpoint for a plain agent: Stop receiving only stops reading; the agent keeps running.
    stop(sessionId: string) {
      const t = turns.get(sessionId)
      const ctrl = controllers.get(sessionId)
      // Only once the turn is dispatched: before that there is nothing running to stop. Never on a
      // routed chat: the server drops the reply when the client stops reading (§2.3, DS3).
      if (
        !t ||
        !ctrl ||
        t.chatMode === 'routed' ||
        (t.phase !== 'waiting' && t.phase !== 'streaming')
      )
        return
      if (t.coding && t.agentId && deps.cancelTask) {
        // A cancel is already on its way.
        if (t.stopped) return
        update(sessionId, { stopped: true, stoppedAt: deps.now() })
        // A turn picked up running knows its task before any frame names it.
        const taskId = t.state.taskId ?? t.reattachTaskId
        if (taskId) cancelThenClose(deps.cancelTask, t.agentId, taskId, ctrl)
        else cancelOnceNamed(deps.cancelTask, sessionId, t.id, t.agentId, ctrl)
        return
      }
      update(sessionId, { stopped: true, stoppedAt: deps.now() })
      ctrl.abort()
    },

    /**
     * Force stop: a coding turn whose Stop hasn't landed stops being read here, now. Its cancel is already out and goes on
     * (`cancelThenClose`, or `cancelOnceNamed`, which then cancels the session's running turn), but nothing here waits
     * for it: the turn ends stopped and `forced`, since the agent may still be running on the server. A turn that was not
     * stopped first, or already ended, is left alone. (Suspending the session can't end it sooner: the server refuses
     * to suspend a session a turn holds, 409 `session_busy`.)
     */
    forceStop(sessionId: string) {
      const t = turns.get(sessionId)
      const ctrl = controllers.get(sessionId)
      if (!t || !ctrl || !t.coding || !t.stopped || !isLivePhase(t.phase)) return
      update(sessionId, { forced: true })
      ctrl.abort()
    },

    /** Drop a turn without saving (delete, user switch). */
    abort(sessionId: string) {
      // Even with no turn: a resume may be waiting to retry for this chat's lock.
      pendingResume.delete(sessionId)
      abortCount.set(sessionId, (abortCount.get(sessionId) ?? 0) + 1)
      const t = turns.get(sessionId)
      if (!t) return
      controllers.get(sessionId)?.abort()
      release(sessionId)
      turns.set(sessionId, { ...t, phase: 'aborted', finalized: true })
      notify()
    },

    /** Discard reply: drop an unsaved reply; the chat stays execution unknown until a reply shows. */
    discard(sessionId: string) {
      const t = turns.get(sessionId)
      if (!t || t.phase !== 'unsaved') return
      unknown.add(sessionId)
      turns.delete(sessionId)
      notify()
    },

    /** Steps recorded for a reply this tab saved, or a routed reply by its trace id (see savedSteps, R7). */
    stepsFor: (messageId: string, traceId?: string | null): Step[] | undefined =>
      stepsOf(core.savedSteps, messageId, traceId),

    /** Every chat's turn, as one array that keeps its identity until the next change (EN-3b). */
    snapshot: (): readonly LiveTurn[] => store.getState().list,

    /** Live turns in this tab, direct and routed (G-10, G-21). */
    liveCount: sending.liveCount,

    /**
     * A routed turn's history check (§5.4): `match` when history holds its reply (routedSettles),
     * `no_match` after a refetch without it (the page re-checks with backoff), `timeout` once those
     * re-checks gave up, `error` when the refetch failed.
     */
    reconcile: routed.reconcile,

    /** Routed turn ends, oldest first (NE-4). */
    ends: (): TurnEnd[] => [...core.ends.values()],

    /** Direct turn ends, oldest first (v1c §5.8). */
    directEnds: (): TurnEnd[] => [...directEnds.values()],

    /** Every end as it is recorded, routed and direct (v1c §5.8). */
    subscribeEnds(listener: (end: TurnEnd) => void) {
      endListeners.add(listener)
      return () => {
        endListeners.delete(listener)
      }
    },

    /** The newest recorded end for one user message (EN-5 outcomes read this). */
    endFor: (sessionId: string, userMessageId: string): TurnEnd | undefined =>
      endOf(core.ends, sessionId, userMessageId),

    /** Whether leaving the page would lose something: a turn still running, or a reply not saved. */
    busy(): boolean {
      for (const t of turns.values()) if (isLivePhase(t.phase) || t.phase === 'unsaved') return true
      return false
    },

    /** Forget a finished turn once history holds it. */
    forget(sessionId: string) {
      const t = turns.get(sessionId)
      if (!t || isLivePhase(t.phase)) return
      turns.delete(sessionId)
      notify()
    },

    /** User switch (or a future logout): abort everything and forget it. */
    clearAll() {
      for (const id of [...turns.keys()]) registry.abort(id)
      turns.clear()
      unknown.clear()
      transcripts.clear()
      core.savedSteps = new Map()
      core.ends = new Map()
      directEnds.clear()
      capped.clear()
      for (const t of capTimers.values()) clearTimeout(t)
      capTimers.clear()
      core.generation++
      pendingResume.clear()
      reconnected.clear()
      reruns.clear()
      notify()
    },
  }
  return registry
}

export type TurnRegistry = ReturnType<typeof createTurnRegistry>
