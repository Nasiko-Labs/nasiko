/**
 * Sending (plan §6.1, EN1-EN4, EN7-EN8): create the chat, save the user row, stream a direct reply and save it
 * (a routed stream goes to `turnRouted`); Run again and Save again. A direct reply is the client's to save.
 */
import { productEvent } from '@nasiko/app-core/analytics'
import { emptyTurn, reduceSseEvent } from './a2aReducer'
import { readSse, SseOverflowError } from '@nasiko/data-access/sse'
import { asFileParts } from './attachments'
import { ChatError, dispatchError, restError, turnFailure } from './errors'
import {
  clientWrites,
  dispatchBody,
  outcomeOf,
  resumeBody,
  tooLongToSend,
  type Outcome,
} from './send'
import { tuning } from './tuning'
import type { SaveMessageBody } from './types'
import type { Core } from './turnCore'
import {
  attemptKeyOf,
  codingStopped,
  fileIdsOf,
  isLivePhase,
  type LiveTurn,
  type RerunFrom,
  type SendInput,
} from './turnMachine'
import type { createRouted } from './turnRouted'

class Unreadable extends Error {}

/** Wait `ms`, or reject with an AbortError once `signal` aborts. */
const pause = (ms: number, signal: AbortSignal) =>
  new Promise<void>((resolve, reject) => {
    const timer = setTimeout(done, ms)
    function done() {
      signal.removeEventListener('abort', abort)
      resolve()
    }
    function abort() {
      clearTimeout(timer)
      reject(new DOMException('Aborted', 'AbortError'))
    }
    signal.addEventListener('abort', abort, { once: true })
  })

export function createSend(core: Core, routed: ReturnType<typeof createRouted>) {
  const { deps, turns, controllers, unknown, transcripts, directEnds, capped, capTimers, saving } =
    core
  const { update, notify, isCurrent, expired, acquire, hold, armIdle, pushFrame, keepSteps } = core
  const { claim, run, started, putDirectEnd, reruns } = core
  const { routedStep, streamRouted } = routed
  /** A direct turn's request: its message, or a resume's continuation after a request was answered. */
  const dispatchOrResumeBody = (t: LiveTurn, sessionId: string) =>
    t.operation === 'resume' && t.resumedRequestId
      ? resumeBody({
          rpcId: deps.newId(),
          messageId: deps.newId(),
          sessionId,
          requestId: t.resumedRequestId,
        })
      : dispatchBody({
          rpcId: deps.newId(),
          messageId: deps.newId(),
          sessionId,
          chatMode: 'direct',
          agentId: t.agentId ?? '',
          text: t.userText,
          fileIds: fileIdsOf(t),
        })

  const liveCount = () => {
    let n = 0
    for (const t of turns.values()) if (isLivePhase(t.phase)) n++
    return n
  }

  async function finalize(sessionId: string) {
    const t = turns.get(sessionId)
    if (!t || t.finalized || t.phase === 'aborted') return
    update(sessionId, { finalized: true })
    // A coding turn's reply is always the server's (CODING_TRANSCRIPT), whatever this chat's row says.
    const clientSaves = !t.coding && clientWrites(transcripts.get(sessionId), 'assistant')
    if (t.stopped) unknown.add(sessionId)
    // A coding turn stopped here or cancelled elsewhere (its task `canceled`) is stopped, never failed, with or without
    // a reply: the server saves what it said. Its `canceled` frame's text is no agent's error.
    if (codingStopped(t) && t.operation !== 'resume' && !t.state.request) {
      update(sessionId, { phase: 'done' })
      return
    }
    const base = outcomeOf(t.state, t.stopped)
    // A coding turn that said part of its reply and then failed still failed: the server saves what it said, and the
    // notice says why it stopped (its `error` event). Only a real failure: its `error` event or a failed task.
    const outcome: Outcome =
      base.kind === 'save' && t.coding && !t.stopped && (t.state.coding.failure || t.state.error)
        ? { kind: 'agent-failed' }
        : base
    // The server saves the resumed reply; history is the truth. A silent or cut-short
    // resume reconciles through history too (EN9), so nothing here marks it failed. So does a coding turn this page
    // picked up running (`reattach`), except one that says it failed: that notice is the turn's own.
    if (
      t.operation === 'resume' ||
      (t.operation === 'reattach' && outcome.kind !== 'agent-failed')
    ) {
      update(sessionId, { phase: outcome.kind === 'paused' ? 'paused' : 'done' })
      return
    }
    switch (outcome.kind) {
      case 'paused':
        update(sessionId, { phase: 'paused' })
        return
      case 'no-reply':
        unknown.add(sessionId)
        update(sessionId, { phase: 'no_reply' })
        return
      case 'agent-failed': {
        const message = t.state.error?.message
        // A coding turn says why it failed (its `error` event); one that never started ran nothing.
        const error = turnFailure(t.state.coding.failure, message)
        if (error.certainty === 'unknown') unknown.add(sessionId)
        update(sessionId, { phase: 'error', error })
        // Kept so a reload shows the failure, not "no reply". Best effort: the card already says it.
        if (message && clientSaves)
          void deps
            .saveMessage(sessionId, { role: 'assistant', content: '', error: { message } })
            .catch(() => undefined)
        return
      }
      case 'save': {
        if (!clientSaves) {
          update(sessionId, { phase: 'done' })
          return
        }
        await saveAssistant(sessionId, outcome.body)
      }
    }
  }

  // quirk: §10.1, §10.4 — the client saves direct replies (lost if the tab closes) and a retry can duplicate them.
  async function saveAssistant(sessionId: string, body: SaveMessageBody) {
    // A save that hangs must not swallow the signal (v1c §5.8): past DIRECT_END_SAVE_CAP_MS the end is
    // recorded as a reply (a turn that is saving has one). Never for a stopped attempt.
    const t0 = turns.get(sessionId)
    const key = t0 ? attemptKeyOf(t0) : ''
    const gen = core.generation
    if (
      t0 &&
      t0.chatMode !== 'routed' &&
      !t0.stopped &&
      (t0.userMessageId || t0.userRowServer) &&
      !directEnds.has(key) &&
      !capped.has(key)
    ) {
      clearTimeout(capTimers.get(sessionId))
      capTimers.set(
        sessionId,
        setTimeout(() => {
          capTimers.delete(sessionId)
          const cur = turns.get(sessionId)
          if (
            gen !== core.generation ||
            !cur ||
            cur.id !== t0.id ||
            cur.phase === 'aborted' ||
            cur.stopped ||
            directEnds.has(key)
          )
            return
          capped.add(key)
          putDirectEnd(cur, 'reply')
        }, tuning.DIRECT_END_SAVE_CAP_MS),
      )
    }
    try {
      const saved = await deps.saveMessage(sessionId, body)
      const steps =
        turns.get(sessionId)?.phase === 'aborted' ? undefined : turns.get(sessionId)?.state.steps
      if (steps?.length) keepSteps(saved.id, steps)
      if (!turns.get(sessionId)?.stopped) unknown.delete(sessionId)
      update(sessionId, { phase: 'done', saved, pendingSave: null, error: null })
      // Persistence refreshes on its own (E4), even after a cap end already notified.
      if (gen === core.generation && turns.get(sessionId)?.phase !== 'aborted')
        deps.onDirectSaved?.(sessionId)
    } catch (err) {
      // A 401 keeps the reply for Save again after signing back in.
      expired(err)
      update(sessionId, {
        phase: 'unsaved',
        pendingSave: body,
        error: restError('save-assistant', err),
      })
    } finally {
      if (t0 && turns.get(sessionId)?.id === t0.id) {
        clearTimeout(capTimers.get(sessionId))
        capTimers.delete(sessionId)
      }
    }
  }

  /**
   * The stream of a coding turn already running (`tasks/resubscribe`), or null when there is nothing to join: the turn
   * ended (or the server cannot find it), or it is still being set up on its server after REATTACH_RETRIES asks. A
   * JSON answer is JSON-RPC's, with HTTP 200; a stream is the turn's frames from now on; any other answer is returned
   * as it came, for the checks every stream goes through.
   */
  async function openReattach(t: LiveTurn, signal: AbortSignal): Promise<Response | null> {
    const resubscribe = deps.resubscribeTask
    if (!resubscribe || !t.agentId || !t.reattachTaskId) return null
    for (let attempt = 0; ; attempt++) {
      const res = await resubscribe(t.agentId, t.reattachTaskId, signal)
      if (!res.ok || !res.headers.get('content-type')?.includes('application/json')) return res
      const answer = (await res.json().catch(() => null)) as {
        error?: { data?: { retryable?: unknown } }
      } | null
      if (answer?.error?.data?.retryable !== true || attempt >= tuning.REATTACH_RETRIES) return null
      await pause(tuning.REATTACH_RETRY_MS, signal)
    }
  }

  async function stream(sessionId: string) {
    const t = turns.get(sessionId)
    if (!t || t.phase === 'aborted') return
    if (t.chatMode === 'routed') return streamRouted(sessionId)
    const tid = t.id
    const ctrl = new AbortController()
    controllers.set(sessionId, ctrl)
    update(sessionId, {
      phase: 'waiting',
      state: emptyTurn(),
      finalized: false,
      idle: false,
      stopped: false,
      error: null,
    })
    let res: Response
    // A reconnect, or a resume: the server saves the reply, so a refusal or a cut stream is settled through history.
    const serverSaves = t.operation === 'resume' || t.operation === 'reattach'
    try {
      if (t.operation === 'reattach') {
        const joined = await openReattach(t, ctrl.signal)
        if (!isCurrent(sessionId, tid)) {
          void joined?.body?.cancel().catch(() => undefined)
          return
        }
        if (!joined) {
          // Nothing to join (it ended between the session's read and this one): its saved reply is history's.
          update(sessionId, { phase: 'done', finalized: true })
          return
        }
        res = joined
      } else {
        res = await deps.dispatch(dispatchOrResumeBody(t, sessionId), ctrl.signal)
      }
      if (!isCurrent(sessionId, tid)) {
        void res.body?.cancel().catch(() => undefined)
        return
      }
    } catch (err) {
      if ((err as { name?: string }).name === 'AbortError') {
        if (turns.get(sessionId)?.stopped) await finalize(sessionId)
        return
      }
      // A reconnect that could not be made runs nothing: the turn goes on, and history shows its reply.
      if (t.operation === 'reattach') {
        update(sessionId, { phase: 'done', finalized: true })
        return
      }
      unknown.add(sessionId)
      update(sessionId, {
        phase: 'error',
        finalized: true,
        error: new ChatError({ phase: 'dispatch', key: 'cutOff', certainty: 'unknown' }),
      })
      return
    }
    if (res.status === 401) {
      // The app redirects to login; no "cut off" copy for an expired session.
      deps.onUnauthorized()
      void res.body?.cancel().catch(() => undefined)
      update(sessionId, { phase: 'aborted', finalized: true })
      return
    }
    if (!res.ok && serverSaves) {
      // 404/409/429 on a resume or a reconnect: reconcile through history instead of a generic error (EN9).
      void res.body?.cancel().catch(() => undefined)
      update(sessionId, { phase: 'done', finalized: true })
      return
    }
    if (!res.ok) {
      const raw = await res.text().catch(() => '')
      let body: unknown = raw
      try {
        body = raw ? JSON.parse(raw) : null
      } catch {
        /* plain text body */
      }
      const error = dispatchError(res.status, body, {
        chatMode: 'direct',
        operation: t.operation,
        coding: !!t.coding,
      })
      if (error.certainty === 'unknown') unknown.add(sessionId)
      update(sessionId, { phase: 'error', finalized: true, error })
      return
    }
    armIdle(sessionId)
    try {
      await readSse(
        res,
        (events) => {
          const cur = turns.get(sessionId)
          if (!cur || cur.id !== tid || cur.phase === 'aborted') return
          let state = cur.state
          let frames = cur.frames
          let steered = cur.steered
          for (const ev of events) {
            frames = pushFrame({ ...cur, frames }, ev.data)
            steered = deps.steered?.(steered, ev.data)
            const r = reduceSseEvent(state, ev)
            state = r.state
            if (r.bad) {
              deps.warn?.('chat: skipped an unreadable stream event', {
                turnId: cur.id,
                frameIndex: frames.length - 1,
              })
              if (state.badFrames > tuning.MAX_BAD_FRAMES) throw new Unreadable()
            }
          }
          armIdle(sessionId)
          turns.set(sessionId, { ...cur, state, frames, steered, phase: 'streaming', idle: false })
          notify()
        },
        {
          signal: ctrl.signal,
          maxEventChars: tuning.MAX_EVENT_CHARS,
          maxStreamBytes: tuning.MAX_TURN_BYTES,
        },
      )
    } catch (err) {
      const cur = turns.get(sessionId)
      if (!cur) return
      if ((err as { name?: string }).name === 'AbortError') {
        if (cur.stopped) await finalize(sessionId)
        return
      }
      if (cur.operation === 'resume' || cur.operation === 'reattach') {
        update(sessionId, { phase: 'done', finalized: true })
        return
      }
      unknown.add(sessionId)
      const key =
        err instanceof SseOverflowError
          ? 'tooLarge'
          : err instanceof Unreadable
            ? 'unreadable'
            : 'cutOff'
      update(sessionId, {
        phase: 'error',
        finalized: true,
        error: new ChatError({ phase: 'stream', key, certainty: 'unknown' }),
      })
      return
    }
    await finalize(sessionId)
  }

  /** Start a turn. Throws ChatError for failures that happen before anything is dispatched. */
  function send(input: SendInput): Promise<LiveTurn> {
    const text = input.text.trim()
    if (!text)
      return Promise.reject(
        new ChatError({ phase: 'save-user', key: 'saveUserFailed', certainty: 'not-dispatched' }),
      )
    productEvent('chat_message_sent', { mode: input.chatMode ?? 'direct' })
    const tooLong = tooLongToSend(text)
    if (tooLong) return Promise.reject(tooLong)
    const isNew = input.create === true || !input.sessionId
    const sessionId = input.sessionId ?? deps.newId()
    const routed = input.chatMode === 'routed'
    // HTTP/1.1 gives a page 6 connections per origin: a 4th live routed stream would starve the app (G-10).
    if (routed && liveCount() >= tuning.MAX_LIVE_TURNS)
      return Promise.reject(
        new ChatError({ phase: 'dispatch', key: 'tooManyLive', certainty: 'not-dispatched' }),
      )
    const agentId = routed ? null : input.agentId
    return claim(
      sessionId,
      'send',
      async () => {
        const existing = turns.get(sessionId)
        if (existing && isLivePhase(existing.phase))
          throw new ChatError({ phase: 'dispatch', key: 'otherTab', certainty: 'not-dispatched' })
        const releaseLock = await acquire(sessionId)
        if (!releaseLock)
          throw new ChatError({ phase: 'dispatch', key: 'otherTab', certainty: 'not-dispatched' })
        const runId = deps.newId()
        hold(sessionId, runId, releaseLock)
        // Ownership is per chat: a send without it keeps what the chat's row already said.
        // Routed turns ignore it: the client never saves their reply, whatever a field says (G-4).
        if (!routed) transcripts.set(sessionId, input.transcript ?? transcripts.get(sessionId))
        const tid = deps.newId()
        turns.set(sessionId, {
          id: tid,
          sessionId,
          agentId,
          userText: text,
          // Shown straight away, as local parts: the bubble names what is being sent while it
          // uploads. `userFilesPending` is what keeps those ids out of a download link.
          userFiles: input.files?.length ? asFileParts(input.files) : undefined,
          userFilesPending: !!input.files?.length,
          phase: isNew ? 'creating' : 'saving_user',
          state: emptyTurn(),
          startedAt: deps.now(),
          idle: false,
          stopped: false,
          finalized: false,
          error: null,
          saved: null,
          pendingSave: null,
          frames: [],
          chatMode: routed ? 'routed' : 'direct',
          ...(!routed && input.coding ? { coding: true } : {}),
          operation: 'send',
          attempt: 'send',
        })
        notify()
        input.onStart?.(sessionId)
        void run(sessionId, runId, async () => {
          if (isNew) {
            const ctrl = new AbortController()
            const timer = setTimeout(() => ctrl.abort(), tuning.CREATE_TIMEOUT_MS)
            try {
              const model = {
                ...(input.model ? { model: input.model } : {}),
                ...(input.effort ? { effort: input.effort } : {}),
              }
              const row = await deps.createSession(
                routed
                  ? { session_id: sessionId, first_prompt: text, ...model }
                  : {
                      session_id: sessionId,
                      agent_id: input.agentId,
                      first_prompt: text,
                      ...(input.mode ? { mode: input.mode } : {}),
                      ...model,
                    },
                ctrl.signal,
              )
              if (!isCurrent(sessionId, tid)) return
              if (!routed) transcripts.set(sessionId, row.transcript ?? input.transcript)
              input.onCreated?.(row)
            } catch (err) {
              expired(err)
              if (!isCurrent(sessionId, tid)) return
              if (routed)
                routedStep(
                  sessionId,
                  { type: 'create_failed' },
                  { error: restError('create', err) },
                )
              else
                update(sessionId, {
                  phase: 'error',
                  finalized: true,
                  error: restError('create', err),
                })
              input.onCreateFailed?.(sessionId, text)
              return
            } finally {
              clearTimeout(timer)
            }
            update(sessionId, { phase: 'saving_user' })
          }
          // Attachments, now that the chat exists: the upload route is scoped to a session, and
          // a new chat has none until create returns. Before the user row, because that row
          // claims the files by id — and before the dispatch, which names the same ids (§7.7).
          let fileIds: string[] = []
          if (input.files?.length) {
            const ctrl = new AbortController()
            controllers.set(sessionId, ctrl)
            try {
              const parts = await deps.uploadFiles(sessionId, input.files, ctrl.signal)
              if (!isCurrent(sessionId, tid)) return
              fileIds = parts.map((p) => p.id)
              // Swap the local placeholders for the saved parts: same chips, now downloadable.
              update(sessionId, { userFiles: parts, userFilesPending: false })
            } catch (err) {
              expired(err)
              if (!isCurrent(sessionId, tid)) return
              // Nothing was dispatched, so this is the same shape of failure as a failed user-row
              // save: the view puts the text back and the user can retry or drop the attachment.
              const error = restError('upload', err)
              if (routed) routedStep(sessionId, { type: 'create_failed' }, { error })
              else update(sessionId, { phase: 'error', finalized: true, error })
              return
            }
          }
          // The client always owns a routed chat's user row (§2.3).
          if (routed || clientWrites(transcripts.get(sessionId), 'user')) {
            try {
              const saved = await deps.saveMessage(sessionId, {
                role: 'user',
                content: text,
                ...(fileIds.length ? { file_ids: fileIds } : {}),
              })
              if (!isCurrent(sessionId, tid)) return
              update(sessionId, { userMessageId: saved.id })
            } catch (err) {
              expired(err)
              if (!isCurrent(sessionId, tid)) return
              if (routed)
                routedStep(
                  sessionId,
                  { type: 'create_failed' },
                  { error: restError('save-user', err) },
                )
              else
                update(sessionId, {
                  phase: 'error',
                  finalized: true,
                  error: restError('save-user', err),
                })
              return
            }
            // A server-owned user row (the proposed `transcript` contract, §10.2) is written
            // without these ids, so its attachments reach the agent but not the transcript.
            // No server sends that field today; revisit with whichever one first does.
          } else update(sessionId, { userRowServer: true })
          if (!isCurrent(sessionId, tid)) return
          await stream(sessionId)
        })
        return started(sessionId)
      },
      text,
    )
  }

  /** Re-dispatch the same message without a new user row. The UI confirms first when needed. */
  // quirk: §10.3 — no dispatch idempotency, so the UI confirms before running a message twice.
  async function runAgain(sessionId: string, from?: RerunFrom): Promise<void> {
    let t = turns.get(sessionId)
    let synthetic = false
    if (!t && from) {
      synthetic = true
      t = {
        id: deps.newId(),
        sessionId,
        agentId: from.agentId,
        userText: from.userText,
        userMessageId: from.userMessageId,
        phase: 'done',
        state: emptyTurn(),
        startedAt: deps.now(),
        idle: false,
        stopped: false,
        finalized: true,
        error: null,
        saved: null,
        pendingSave: null,
        frames: [],
        chatMode: from.chatMode === 'routed' ? 'routed' : 'direct',
        ...(from.chatMode !== 'routed' && from.coding ? { coding: true } : {}),
        operation: 'send',
        attempt: 'send',
      }
      turns.set(sessionId, t)
    }
    if (!t || isLivePhase(t.phase) || t.operation === 'resume' || t.phase === 'aborted') return
    const turn = t
    try {
      await claim(sessionId, 'runAgain', async () => {
        const releaseLock = await acquire(sessionId)
        if (!releaseLock)
          throw new ChatError({ phase: 'dispatch', key: 'otherTab', certainty: 'not-dispatched' })
        const runId = deps.newId()
        hold(sessionId, runId, releaseLock)
        unknown.delete(sessionId)
        const n = (reruns.get(sessionId) ?? 0) + 1
        reruns.set(sessionId, n)
        // Direct or routed, a Run again is its own attempt (v1c §5.8), so its end isn't the earlier attempt's.
        update(sessionId, { startedAt: deps.now(), operation: 'rerun', attempt: `rerun:${n}` })
        void run(sessionId, runId, () => stream(sessionId))
        return turns.get(sessionId) ?? turn
      })
    } catch (err) {
      // The history turn made for this Run again never started: don't leave it behind.
      if (synthetic && turns.get(sessionId) === turn) {
        turns.delete(sessionId)
        notify()
      }
      throw err
    }
  }

  /** Save again after a failed assistant save. Unknown outcomes check history first (EN7). */
  async function saveAgain(sessionId: string): Promise<void> {
    const t = turns.get(sessionId)
    // One save at a time: a double click must not post the reply twice.
    if (!t || t.phase !== 'unsaved' || !t.pendingSave || saving.has(sessionId)) return
    saving.add(sessionId)
    try {
      // quirk: §10.4 — no idempotent writes, so an ambiguous save checks history before retrying.
      if (t.error?.certainty === 'unknown' && t.userMessageId) {
        let exists: boolean
        try {
          exists = await deps.replyExists(sessionId, t.userMessageId, t.pendingSave.content)
        } catch (err) {
          // Couldn't check: stay unsaved with this error so the notice says what happened.
          expired(err)
          update(sessionId, { error: restError('save-assistant', err) })
          return
        }
        if (exists) {
          update(sessionId, { phase: 'done', pendingSave: null, error: null })
          deps.onDirectSaved?.(sessionId)
          return
        }
      }
      await saveAssistant(sessionId, t.pendingSave)
    } finally {
      saving.delete(sessionId)
    }
  }

  return { send, runAgain, saveAgain, stream, liveCount }
}
