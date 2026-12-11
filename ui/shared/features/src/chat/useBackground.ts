/**
 * A coding session's background phases on its page (`SessionView`): which to follow (the phase a turn's terminal frame
 * names, and the one the session says runs, so a reload picks it up), what each says of the turn that launched it
 * (`BackgroundNews`, laid over that turn's card by `shownCoding.ts`), the cycles of the agent's own that history doesn't
 * hold yet, placed after their phase's turn, and the session's agent map, read from the same state as the cards.
 */
import { useQueryClient } from '@tanstack/react-query'
import { useEffect, useMemo } from 'react'
import { uuid } from '@nasiko/ui/lib/utils'
import { agentEntries, type AgentEntry, type MapTurn } from './agentMap'
import { announce } from './announce'
import {
  backgroundEnd,
  cycleSaved,
  launchedBackground,
  overlaySubagents,
  pickSubagents,
  sessionBackgroundNews,
  type BackgroundCycle,
} from './coding/background'
import { cancelCodingTask, resubscribeCodingTask } from './coding/api'
import {
  followBackground,
  isFollowing,
  releaseSessionBackground,
  retryAfterMs,
  retryBackground,
  stopBackgroundAgents,
  useBackgroundFollows,
  type Follow,
  type FollowDeps,
} from './coding/follow'
import type { SessionBackground } from './coding/types'
import { emptyCoding, hasCodingContent, subagentOf, type CodingState } from './codingEvents'
import { withAnswers } from './codingLog'
import { useRememberedClocks, useRememberedCoding } from './codingMemory'
import { agentCopy } from './coding/agentCopy'
import { invalidateChat } from './registry'
import { turnCoding, type BackgroundNews } from './shownCoding'
import { isLivePhase, type LiveTurn } from './turnRegistry'
import type { DisplayTurn } from './turnModel'
import type { HitlDto } from './types'

type Turn = DisplayTurn<LiveTurn>

/** A cycle of the agent's own that history doesn't hold yet, drawn after its phase's turn. */
export interface LiveCycle extends BackgroundCycle {
  /** Still being written: its phase streams and it is the newest. */
  running: boolean
}

export interface SessionBackgroundView {
  /** Each launching turn's news, by its key; a stable map until a phase or the turns change. */
  news: ReadonlyMap<string, BackgroundNews>
  /** The live cycles after each turn, by that turn's key (`end` when no turn is theirs yet). */
  cycles: ReadonlyMap<string, readonly LiveCycle[]>
  /** A background phase runs: the header says agents are working. */
  working: boolean
  /** Why the session's last phase ended, once it has (in words). */
  ended: string | null
  /** Stop every agent still at work, while a phase this page follows runs; resolves to what to say. */
  stopAll?: () => Promise<string>
  /** Stop all was asked and the phase has not said the agents stopped yet: it stays pressed, never asked twice. */
  stoppingAll: boolean
  /**
   * Whether an approval belongs to a background phase (any this page knows of, read now or not): its answer reaches the
   * agent there, and that phase's own stream shows what follows, so no turn is resumed for it.
   */
  ownsRequest(request: Pick<HitlDto, 'id' | 'execution'>): boolean
}

/** A coding subagent's question (`question.subagent`, who asked), not the turn's own. */
export function subagentAsked(question: object | null | undefined): boolean {
  const who = question && 'subagent' in question ? question.subagent : null
  return typeof who === 'object' && who !== null
}

/** The task a turn launched: named by its live terminal frame, or by its saved reply. */
const launchedBy = (t: Turn): string | null =>
  t.live?.state.backgroundTaskId ?? launchedBackground(t.replies)?.taskId ?? null

const NO_NEWS: ReadonlyMap<string, BackgroundNews> = new Map()
const NO_CYCLES: ReadonlyMap<string, readonly LiveCycle[]> = new Map()

/** Phases this page announced the end of, so a page that comes back doesn't say it again. */
const announced = new Set<string>()

export function useSessionBackground({
  sessionId,
  enabled,
  agentId,
  running,
  turns,
  historyUpdatedAt,
}: {
  sessionId: string
  /** A coding session's chat: nothing else has a background phase. */
  enabled: boolean
  /** The user's harness agent, which `tasks/resubscribe` and `tasks/cancel` go through. */
  agentId: string | null
  /** The phase the session says runs (`GET /api/sessions/{id}` `background`). */
  running: SessionBackground | null | undefined
  turns: readonly Turn[]
  /** When history was last read: once it is newer than a finished phase's end, it holds every cycle. */
  historyUpdatedAt: number
}): SessionBackgroundView {
  const client = useQueryClient()
  const follows = useBackgroundFollows(sessionId)
  const deps = useMemo<FollowDeps>(
    () => ({
      resubscribe: (agent, taskId, signal) => resubscribeCodingTask(agent, taskId, uuid(), signal),
      cancel: (agent, taskId) => cancelCodingTask(agent, taskId, uuid()),
      refresh: (sid) => void invalidateChat(client, sid),
      now: () => Date.now(),
    }),
    [client],
  )

  // What to follow: the phase a turn's end named, and the one the session says runs (on a reload, from its reply).
  const liveTask = turns.findLast((t) => t.live?.state.backgroundTaskId)?.live
  const liveTaskId = liveTask?.state.backgroundTaskId ?? null
  const liveUser = liveTask?.userMessageId ?? null
  const runningId = running?.task_id ?? null
  const runningUser = runningId
    ? (turns.find((t) => launchedBy(t) === runningId)?.user?.id ?? null)
    : null
  useEffect(() => {
    if (!enabled || !agentId) return
    if (liveTaskId)
      followBackground(deps, { sessionId, agentId, taskId: liveTaskId, userMessageId: liveUser })
    if (runningId)
      followBackground(deps, { sessionId, agentId, taskId: runningId, userMessageId: runningUser })
  }, [enabled, agentId, deps, sessionId, liveTaskId, liveUser, runningId, runningUser])

  // A read that was lost is tried again, later each time (`retryAfterMs`), while a turn or the session names its phase;
  // nothing else reads it again early. Each loss is a new follow object, so each schedules its own retry.
  const lost = follows.find(
    (f) => f.phase === 'lost' && (f.taskId === runningId || f.taskId === liveTaskId),
  )
  useEffect(() => {
    if (!enabled || !agentId || !lost) return
    const target = { sessionId, agentId, taskId: lost.taskId }
    const timer = setTimeout(() => retryBackground(deps, target), retryAfterMs(lost.failures))
    return () => clearTimeout(timer)
  }, [enabled, agentId, deps, sessionId, lost])

  // Leaving the session lets its phases go (another visit follows them again).
  useEffect(() => () => releaseSessionBackground(sessionId), [sessionId])

  // A phase that ends while this page reads it says why, once.
  useEffect(() => {
    for (const f of follows) {
      const reason = f.state.turn.backgroundEnded?.reason
      if (f.phase !== 'ended' || reason === undefined || announced.has(f.taskId)) continue
      announced.add(f.taskId)
      announce(agentCopy.agentMap.ended[backgroundEnd(reason)])
    }
  }, [follows])

  // Only a coding session's chat has background phases: any other chat reads none.
  const remembered = useRememberedCoding()
  const news = useMemo(
    () =>
      enabled ? newsByTurn(turns, follows, running, (t) => turnStream(t, remembered)) : NO_NEWS,
    [enabled, turns, follows, running, remembered],
  )
  const cycles = useMemo(
    () => (enabled ? liveCycles(turns, follows, historyUpdatedAt, runningId) : NO_CYCLES),
    [enabled, turns, follows, historyUpdatedAt, runningId],
  )
  const following = follows.filter((f) => isFollowing(f))
  const runningEnded = follows.some((f) => f.taskId === runningId && f.phase === 'ended')
  const working = following.length > 0 || (!!runningId && !runningEnded)
  return {
    news,
    cycles,
    working,
    ownsRequest: (request) => ownedBy(request, turns, follows, runningId),
    ended: working ? null : endedWords(turns, follows),
    stoppingAll: following.some((f) => f.stopAsked),
    stopAll: following.length
      ? async () => {
          const answers = await Promise.all(following.map((f) => stopBackgroundAgents(deps, f)))
          const t = agentCopy.agentMap
          return answers.includes('asked')
            ? t.stopAllAsked
            : answers.includes('failed')
              ? t.stopAllFailed
              : t.stopAllOver
        }
      : undefined,
  }
}

/**
 * Whether `request` was asked in a background phase: the phase records its own task as the request's
 * `execution.task_id`. Every phase this page knows of counts (each followed one, in any state, the one the session says
 * runs, and every one a turn launched, live or saved), and a request a followed phase's frames carried.
 */
export function ownedBy(
  request: Pick<HitlDto, 'id' | 'execution'>,
  turns: readonly Turn[],
  follows: readonly Follow[],
  runningId: string | null,
): boolean {
  const taskId = request.execution.task_id
  if (taskId) {
    if (taskId === runningId || follows.some((f) => f.taskId === taskId)) return true
    if (turns.some((t) => launchedBy(t) === taskId)) return true
  }
  return follows.some(
    (f) =>
      f.state.turn.request?.id === request.id ||
      Object.hasOwn(f.state.subagents.approvals, request.id),
  )
}

/** What this tab saw of a turn: its live state while it streams something, else what it remembers of it. */
export function turnStream(
  t: Turn,
  remembered: Readonly<Record<string, CodingState>>,
): CodingState | undefined {
  const liveCoding = t.live?.state.coding
  if (liveCoding && hasCodingContent(liveCoding)) return liveCoding
  const userId = t.user?.id
  return userId && Object.hasOwn(remembered, userId) ? remembered[userId] : undefined
}

/** A word on some subagents: a turn's own work, or a phase's news, and whether more of it still comes. */
interface Word {
  coding: CodingState
  live: boolean
}

/**
 * Each turn's news (`BackgroundNews`, read by `shownCoding.ts` `turnCoding` for its card and the agent map alike).
 *
 * A subagent belongs to the EARLIEST turn whose own work (its saved snapshot or what this tab saw of it) holds it; one
 * that started another goes with it, and one first seen in a phase's news goes with its parent, else with the turn that
 * launched the phase. A subagent carried into a later turn (a new message took the session over while it worked) is
 * shown under its own turn only: the later turns hide it, and what they and their phases say of it is laid over it
 * there. A turn's own phase (the session's word, then its frames) comes first, then each later turn and its phase.
 */
export function newsByTurn(
  turns: readonly Turn[],
  follows: readonly Follow[],
  running: SessionBackground | null | undefined,
  streamOf: (t: Turn) => CodingState | undefined,
): Map<string, BackgroundNews> {
  const mine = turns.filter((t) => !t.cycle)
  const words: {
    turn: Turn
    own: Word | null
    phase: (Word & { taskId: string }) | null
    /** The phase's word on the calls this turn left open (`turn_call`). */
    calls: CodingState | null
  }[] = mine.map((t) => {
    const coding = turnCoding({
      stream: streamOf(t),
      saved: t.replies,
      fromHistory: true,
      partial: false,
    })
    const taskId =
      launchedBy(t) ??
      follows.find((f) => f.userMessageId && f.userMessageId === t.user?.id)?.taskId ??
      null
    const f = taskId ? follows.find((x) => x.taskId === taskId) : undefined
    const fromSession =
      taskId && running?.task_id === taskId ? sessionBackgroundNews(running) : null
    const news = f ? overlaySubagents(fromSession ?? emptyCoding(), f.state.subagents) : fromSession
    return {
      turn: t,
      calls: f?.state.turnCalls.order.length ? f.state.turnCalls : null,
      own: coding ? { coding, live: !!t.live && isLivePhase(t.live.phase) } : null,
      phase: taskId
        ? {
            taskId,
            coding: news ?? emptyCoding(),
            live: (!!f && isFollowing(f)) || (!!fromSession && f?.phase !== 'ended'),
          }
        : null,
    }
  })
  // Whose each subagent is, in the order the session saw them; and each background command (the same rule).
  const owner = new Map<string, string>()
  const taskOwner = new Map<string, string>()
  const claim = (s: CodingState, key: string) => {
    for (const id of s.subagentOrder) {
      if (owner.has(id)) continue
      const parent = subagentOf(s, id)?.parentId
      owner.set(id, (parent ? owner.get(parent) : undefined) ?? key)
    }
    for (const id of s.taskOrder) if (!taskOwner.has(id)) taskOwner.set(id, key)
  }
  for (const w of words) {
    if (w.own) claim(w.own.coding, w.turn.key)
    if (w.phase) claim(w.phase.coding, w.turn.key)
  }
  const out = new Map<string, BackgroundNews>()
  words.forEach((w, i) => {
    const key = w.turn.key
    const mineOnly = (id: string) => owner.get(id) === key
    const myTask = (id: string) => taskOwner.get(id) === key
    const hide = (w.own?.coding.subagentOrder ?? []).filter((id) => !mineOnly(id))
    let overlay: CodingState | null = null
    let live = false
    const lay = (word: Word | null) => {
      const picked = word && pickSubagents(word.coding, mineOnly, myTask)
      if (!picked) return
      overlay = overlay ? overlaySubagents(overlay, picked) : picked
      live ||= word.live
    }
    lay(w.phase)
    for (const later of words.slice(i + 1)) {
      lay(later.own)
      lay(later.phase)
    }
    // A turn's own phase still running keeps its subagents at work, whatever it says of them yet.
    live ||= !!w.phase?.live
    if (!w.phase && !overlay && !hide.length) return
    out.set(key, {
      taskId: w.phase?.taskId ?? null,
      overlay,
      live,
      ...(hide.length ? { hide } : {}),
      ...(w.calls ? { calls: w.calls } : {}),
    })
  })
  return out
}

/** The turn a phase's cycles follow: the last of its own saved cycles, else the turn that launched it. */
function anchorOf(turns: readonly Turn[], f: Follow): string {
  const own = turns.findLast(
    (t) =>
      t.cycle?.taskId === f.taskId ||
      launchedBy(t) === f.taskId ||
      (!!f.userMessageId && t.user?.id === f.userMessageId),
  )
  return own?.key ?? 'end'
}

/**
 * Cycles history doesn't hold yet, by the turn they follow. Once the phase is over (it ended, or the session no longer
 * names it) and history was read after this page stopped reading it, history holds all; a read that was only lost
 * while the phase runs hides nothing it showed.
 */
export function liveCycles(
  turns: readonly Turn[],
  follows: readonly Follow[],
  historyUpdatedAt: number,
  runningId: string | null,
): Map<string, LiveCycle[]> {
  const out = new Map<string, LiveCycle[]>()
  for (const f of follows) {
    if (!f.state.cycles.length) continue
    const over = f.phase === 'ended' || (!isFollowing(f) && f.taskId !== runningId)
    if (over && f.settledAt !== null && historyUpdatedAt > f.settledAt) continue
    const saved = turns.flatMap((t) => (t.cycle?.taskId === f.taskId ? t.replies : []))
    const held = new Set(turns.flatMap((t) => t.replies.map((m) => m.id)))
    const newest = f.state.cycles.at(-1)
    // A cycle the stream says it saved is replaced by that message once history holds it; one it marks nothing on, by
    // its text or calls (the fallback).
    const inHistory = (c: BackgroundCycle) =>
      c.messageId ? held.has(c.messageId) : cycleSaved(c, saved)
    const shown = f.state.cycles
      .filter((c) => hasCodingContent(c.coding) && !inHistory(c))
      .map((c) => ({
        ...c,
        key: `${f.taskId}:${c.key}`,
        running: isFollowing(f) && c === newest && !c.closed,
      }))
    if (!shown.length) continue
    const anchor = anchorOf(turns, f)
    out.set(anchor, [...(out.get(anchor) ?? []), ...shown])
  }
  return out
}

/** Why the newest phase ended, in words: as this page saw it end, else as its launching reply recorded it. */
function endedWords(turns: readonly Turn[], follows: readonly Follow[]): string | null {
  const seen = follows.findLast((f) => f.phase === 'ended' && f.state.turn.backgroundEnded)
  if (seen) return agentCopy.agentMap.ended[backgroundEnd(seen.state.turn.backgroundEnded?.reason)]
  for (const t of [...turns].reverse()) {
    const saved = launchedBackground(t.replies)
    if (saved?.ended) return agentCopy.agentMap.ended[saved.ended]
    if (saved) return null
  }
  return null
}

/**
 * The session's agent map: every turn's work as its card shows it (`turnCoding`, with the same inputs `TurnView` reads),
 * and the agents in it.
 */
export function useAgentMap(
  turns: readonly Turn[],
  news: ReadonlyMap<string, BackgroundNews>,
  enabled: boolean,
): AgentEntry[] {
  const remembered = useRememberedCoding()
  const clocks = useRememberedClocks()
  return useMemo(() => {
    if (!enabled) return []
    // Each answered request's outcome, as the turns' own rows read it ("Declined npm"), wherever its turn shows it.
    const answered = Object.fromEntries(
      turns.flatMap((t) =>
        t.requests.filter((r) => r.status !== 'pending').map((r) => [r.id, r.status]),
      ),
    )
    const mapTurns: MapTurn[] = turns.flatMap((t) => {
      if (t.cycle) return []
      const live = t.live
      const stream = turnStream(t, remembered)
      const clockKey = live?.userMessageId ?? t.user?.id
      const clock = clockKey && Object.hasOwn(clocks, clockKey) ? clocks[clockKey] : undefined
      const turnNews = news.get(t.key)
      const shown = turnCoding({
        stream,
        saved: t.replies,
        fromHistory: true,
        partial: live ? live.operation === 'reattach' : !!clock?.partial,
        news: turnNews,
      })
      return [
        {
          key: t.key,
          text: t.user?.content ?? live?.userText ?? '',
          coding: shown && withAnswers(shown, answered),
          live: (!!live && isLivePhase(live.phase)) || !!turnNews?.live,
        },
      ]
    })
    return agentEntries(mapTurns)
  }, [turns, news, enabled, remembered, clocks])
}
