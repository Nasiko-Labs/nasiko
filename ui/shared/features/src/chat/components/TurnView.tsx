/**
 * One turn, top to bottom (plan §7.4, DS1): user message → saved replies and answered requests →
 * pending request → reply → file chips → activity → footer (Copy · usage · View trace) → notices.
 * Each notice has one primary action. A coding turn adds its timer row under the message, folding what it did in order
 * (`TurnTimer`, `CodingActivity`: its messages between its calls, a pending approval in its call's place); its reply is
 * the answer it ended on, and a running turn ends on what the agent does now (`LiveActivity`).
 * The transcript is a plain region: nothing here is a live region; StatusAnnouncer speaks (§8.1).
 */
import { ChevronDown, ChevronUp, FileDown, Loader2, Wrench } from 'lucide-react'
import { memo, useEffect, useId, useState, type ReactNode } from 'react'
import { Link } from '@tanstack/react-router'
import { Button, asButton } from '@nasiko/ui/primitives/button'
import { apiUrl } from '@nasiko/data-access/client'
import { fmtLatency } from '@nasiko/ui/lib/format'
import { cn } from '@nasiko/ui/lib/utils'
import { useFrozenNow } from '@nasiko/app-core/useReturnTick'
import { useSlots } from '@nasiko/app-core/edition/edition-context'
import { replyText, type Step } from '../a2aReducer'
import { agentCopy } from '../coding/agentCopy'
import { copy, type ErrorKey } from '../copy'
import { refusalOf, savedCodingTurnError, savedTurnError, type ChatError } from '../errors'
import { keyed } from '../keyed'
import { agentLabel, usageFromMessage, usageFromMeta } from '../format'
import { splitStopped } from '../normalize'
import { replySaved, type DisplayTurn, type ReplyStatus } from '../turnModel'
import { codingStopped, isLivePhase, type LiveTurn } from '../turnRegistry'
import { tuning } from '../tuning'
import { MessageAttachments } from './Attachments'
import type { ChatMessage, FilePart, HitlDto } from '../types'
import { Markdown } from './Markdown'
import { KnownEmpty, RoutedLive, RoutedSavedReply, type RoutedContext } from './RoutedTurn'
import {
  CopyReply,
  CopyTurnLink,
  ErrorNotice,
  UsageChip,
  WaitingLine,
  type NoticeAction,
} from './turnParts'
import { LINK, LINK_BUTTON, STEP_CHIP, TOUCH } from './turnStyles'
import { RecordedCallsFor } from './RecordedCalls'
import { StepIcon } from './StepIcon'
import { ParallelGroup } from './ParallelGroup'
import { RequestCard, type RequestActions } from './RequestCard'
import { CodingActivity } from './CodingActivity'
import {
  codingApprovalFor,
  endingRefusal,
  hasCodingContent,
  type CodingApprovalView,
  type CodingState,
} from '../codingEvents'
import { subagentPhase, turnLog, withAnswers, type TurnTime } from '../codingLog'
import { rememberClock, rememberCoding, useRecalledClock, useRecalledCoding } from '../codingMemory'
import { isCodingApproval } from '../serverContract'
import { turnCoding, type BackgroundNews } from '../shownCoding'
import { ReplyConnect } from './AgentApps'
import { LiveActivity } from './LiveActivity'
import { TurnTimer } from './TurnTimer'
import { useNow } from '../hooks'

/** A message this tab sent to a running turn: taken by it, or `queued` (409 turn_not_running) to send once it ends. */
export interface Steer {
  id: string
  text: string
  turn: string
  queued?: boolean
}

export interface TurnHandlers {
  /** Open the trace sheet; `fresh` while spans may still be arriving (§7.5). */
  viewTrace(traceId: string, fresh: boolean): void
  refresh(): void
  runAgain(): void
  saveAgain(): void
  discard(): void
  tryAgain(): void
  /** 400 "Edit and send": put the message back in the composer. */
  editMessage(text: string): void
  /** Steps of a reply this tab saved (by message id, or a routed reply's trace id), so a finished turn keeps its steps. */
  stepsFor?(messageId: string, traceId?: string | null): Step[] | undefined
  requests: RequestActions
}

function StepChip({ step }: { step: Step }) {
  const [open, setOpen] = useState(false)
  const detailId = useId()
  return (
    <li className="max-w-60">
      <Button
        type="button"
        variant="outline"
        size="xs"
        className={STEP_CHIP}
        aria-expanded={step.detail ? open : undefined}
        aria-controls={step.detail ? detailId : undefined}
        onClick={() => setOpen((v) => !v)}
      >
        <StepIcon status={step.status} />{' '}
        <span className="truncate">
          {step.name === 'run_dynamic_workflow'
            ? copy.delegateLabel(step.subTasks?.length ?? 0)
            : step.name}
        </span>
        {step.durationMs ? (
          <span className="tabular-nums">{fmtLatency(step.durationMs)}</span>
        ) : null}
      </Button>
      {open && step.detail ? (
        <p id={detailId} className="mt-1 text-xs break-words text-muted-foreground">
          {step.detail}
        </p>
      ) : null}
    </li>
  )
}

function StepChips({ steps, live }: { steps: Step[]; live: boolean }) {
  const failed = steps.some((s) => s.status === 'error')
  // Open while live or failed, collapsed once done, unless the user chose (§7.4).
  const [chosen, setOpen] = useState<boolean | null>(null)
  const open = chosen ?? (live || failed)
  const listId = useId()
  if (!steps.length) return null
  const total = steps.reduce((n, s) => n + (s.durationMs ?? 0), 0)
  // One toggle that stays mounted, so focus stays on it when the list opens or closes.
  return (
    <div className="space-y-1.5">
      <Button
        type="button"
        variant="outline"
        size="xs"
        className={cn(STEP_CHIP, 'max-w-none')}
        aria-expanded={open}
        aria-controls={listId}
        onClick={() => setOpen(!open)}
      >
        <Wrench className="size-3.5" aria-hidden /> {copy.tools(steps.length)}
        {total ? ` · ${fmtLatency(total)}` : ''}{' '}
        {open ? (
          <ChevronUp className="size-3" aria-hidden />
        ) : (
          <ChevronDown className="size-3" aria-hidden />
        )}
      </Button>
      {open ? (
        <ul id={listId} className="flex flex-wrap gap-1.5" aria-label={copy.steps}>
          {steps.map((s) => (
            <StepChip key={s.key} step={s} />
          ))}
        </ul>
      ) : null}
      {steps
        .filter((s) => s.subTasks?.length)
        .map((s) => (
          <ParallelGroup key={`pg-${s.key}`} tasks={s.subTasks ?? []} executionId={s.executionId} />
        ))}
    </div>
  )
}

function FileChips({ files }: { files: FilePart[] }) {
  if (!files.length) return null
  return (
    <div className="flex flex-wrap gap-2">
      {files.map((f) => (
        <a
          key={f.id}
          href={apiUrl(`/api/chat/files/${encodeURIComponent(f.id)}/download`).href}
          download
          className={cn(
            'inline-flex items-center gap-1 rounded-md border border-border px-2 py-1 text-xs hover:bg-muted',
            TOUCH,
          )}
        >
          <FileDown className="size-3.5" aria-hidden /> {f.name}
          {f.size ? ` · ${Math.max(1, Math.round(f.size / 1024))} KB` : ''}
        </a>
      ))}
    </div>
  )
}

/**
 * The only direct part that ticks each second: its elapsed time, until the reply starts. A coding turn says what it
 * does instead (`LiveActivity`).
 */
function Waiting({
  live,
  agentName,
  harness,
  now: fixed,
}: {
  live: LiveTurn
  agentName: string
  harness?: string
  now?: number
}) {
  const now = useNow(1000, fixed)
  const secs = Math.max(0, Math.floor((now - live.startedAt) / 1000))
  // A coding turn waiting for its session's sandbox to start or resume (HARNESS_SESSIONS.md §3).
  const label =
    live.state.sandbox === 'starting'
      ? harness
        ? copy.phaseStartingHarness(harness)
        : copy.phaseStartingSession
      : live.phase === 'creating'
        ? copy.phaseStarting
        : copy.phaseWaiting(agentName)
  return <WaitingLine label={label} secs={secs} testId="turn-working" />
}

/** The line under a coding turn that ended right after the mode refused a call, saying why it stopped there. */
function RefusalEnd({ coding, agent }: { coding: CodingState; agent: string }) {
  if (!endingRefusal(coding)) return null
  const mode = coding.mode?.canonical
  return (
    <p className="text-sm text-muted-foreground" data-testid="turn-ended-on-refusal">
      {mode === 'plan'
        ? copy.coding.endedOnPlanRefusal(agent)
        : copy.coding.endedOnRefusal(
            agent,
            mode ? copy.coding.modeLabel(mode) : copy.coding.theSessionMode,
          )}
    </p>
  )
}

/** A coding turn the server refused, or that could not start: no agent ran, so no agent page or logs help. */
const CODING_REFUSALS: ReadonlySet<ErrorKey> = new Set([
  'codingSessionLimit',
  'codingSessionBusy',
  'codingTurnRunning',
  'codingSessionsOff',
  'codingNotConfigured',
  'codingStartFailed',
  'codingSessionGone',
])

/**
 * The §6.6 actions for an error. Rejected-before-run errors each get their own way out:
 * 400 edit and send, 403 the agent's page, 404/503 Agents, 429 retry, a coding refusal Retry when it may work. An
 * error the server said won't work again (`retryable: false`) offers no Run again or Retry.
 */
function errorActions(
  error: ChatError,
  text: string,
  agentId: string | null,
  handlers: TurnHandlers,
): { actions: NoticeAction[]; links?: React.ReactNode } {
  if (error.certainty === 'not-dispatched')
    return { actions: [{ label: copy.tryAgain, onClick: handlers.tryAgain, primary: true }] }
  const again = error.retryable !== false
  if (error.certainty === 'rejected-before-run') {
    if (CODING_REFUSALS.has(error.key))
      return {
        actions: again ? [{ label: copy.retry, onClick: handlers.runAgain, primary: true }] : [],
      }
    switch (error.key) {
      case 'rateLimited':
        return { actions: [{ label: copy.retry, onClick: handlers.runAgain, primary: true }] }
      case 'badRequest':
        return {
          actions: [
            { label: copy.editAndSend, onClick: () => handlers.editMessage(text), primary: true },
          ],
        }
      case 'forbidden':
        return {
          actions: [],
          links: agentId ? (
            <Link
              to="/agents/$agentId"
              params={{ agentId }}
              search={{}}
              {...asButton({ size: 'sm', className: TOUCH })}
            >
              {copy.openAgent}
            </Link>
          ) : (
            <Link to="/agents" search={{}} {...asButton({ size: 'sm', className: TOUCH })}>
              {copy.agentsPage}
            </Link>
          ),
        }
      default:
        return {
          actions: [],
          links: (
            <Link to="/agents" search={{}} {...asButton({ size: 'sm', className: TOUCH })}>
              {copy.agentsPage}
            </Link>
          ),
        }
    }
  }
  return {
    actions: [
      { label: copy.refreshStatus, onClick: handlers.refresh, primary: true },
      ...(again ? [{ label: copy.runAgain, onClick: handlers.runAgain }] : []),
    ],
  }
}

type TimelineItem =
  { kind: 'reply'; at: number; m: ChatMessage } | { kind: 'receipt'; at: number; r: HitlDto }

/** Saved replies and answered requests, oldest first; on a tie the question comes before the reply. */
function timeline(replies: ChatMessage[], receipts: HitlDto[]): TimelineItem[] {
  const items: TimelineItem[] = [
    ...replies.map((m) => ({ kind: 'reply' as const, at: Date.parse(m.timestamp) || 0, m })),
    ...receipts.map((r) => ({ kind: 'receipt' as const, at: Date.parse(r.created_at) || 0, r })),
  ]
  return items.sort(
    (a, b) => a.at - b.at || (a.kind === b.kind ? 0 : a.kind === 'receipt' ? -1 : 1),
  )
}

/** Several pending requests in one turn: one card at a time, "Request i of N" (§6.8). */
function PendingRequests({
  requests,
  agentName,
  actions,
  focusRequestId,
  codingFor,
}: {
  requests: HitlDto[]
  agentName: (r: HitlDto) => string
  actions: RequestActions
  focusRequestId?: string
  /** A harness session's approval joined to its call, by request id, when the live stream has it. */
  codingFor?: (id: string) => CodingApprovalView | undefined
}) {
  const [index, setIndex] = useState(0)
  // A Waiting row asked for this request (v1c E5): the pager shows it.
  const [focusedFor, setFocusedFor] = useState<string | undefined>()
  if (focusRequestId && focusRequestId !== focusedFor) {
    setFocusedFor(focusRequestId)
    const at = requests.findIndex((r) => r.id === focusRequestId)
    if (at >= 0 && at !== index) setIndex(at)
  }
  if (!requests.length) return null
  const i = Math.min(index, requests.length - 1)
  const r = requests[i]
  return (
    <div className="space-y-2">
      {requests.length > 1 ? (
        <nav
          className="flex items-center gap-2 text-xs text-muted-foreground"
          aria-label={copy.request.pagerLabel}
        >
          {/* aria-disabled, not disabled: a disabled button drops the keyboard focus it holds. */}
          <Button
            size="xs"
            variant="outline"
            className={cn(TOUCH, 'aria-disabled:opacity-50')}
            aria-disabled={i === 0}
            onClick={() => i > 0 && setIndex(i - 1)}
          >
            {copy.request.previous}
          </Button>
          <span className="tabular-nums">{copy.request.pager(i + 1, requests.length)}</span>
          <Button
            size="xs"
            variant="outline"
            className={cn(TOUCH, 'aria-disabled:opacity-50')}
            aria-disabled={i === requests.length - 1}
            onClick={() => i < requests.length - 1 && setIndex(i + 1)}
          >
            {copy.request.next}
          </Button>
        </nav>
      ) : null}
      <RequestCard
        key={r.id}
        id={`request-${r.id}`}
        request={r}
        agentName={agentName(r)}
        actions={actions}
        label={requests.length > 1 ? copy.request.pager(i + 1, requests.length) : undefined}
        coding={codingFor?.(r.id)}
      />
    </div>
  )
}

function TurnViewBody({
  turn,
  latest,
  agentName,
  agentId,
  sessionId,
  now,
  status,
  handlers,
  routed,
  recorded = false,
  focusRequestId,
  harness,
  background,
  heldRequests,
  steers,
  linked = false,
}: {
  turn: DisplayTurn<LiveTurn>
  latest: boolean
  agentName: string
  /**
   * A coding session's harness, by its display name (its chat identity's `name`, "Codex"): "Starting Codex…" while
   * the session's sandbox starts, and the session-limit error names it. Unset on every other chat.
   */
  harness?: string
  agentId: string | null
  sessionId: string
  /** A fixed clock (tests). Without it only the parts that show time tick, each on its own. */
  now?: number
  status: ReplyStatus
  handlers: TurnHandlers
  /** A routed chat: the v1b anatomy (answer first, Activity, attribution, §5.5 end states). */
  routed?: RoutedContext
  /**
   * A recorded harness chat: each reply's tool calls show as chips above its text (v1c §5.7). A coding session's saved
   * replies (`harness`) show theirs as its work log's rows instead, under the turn's timer row.
   */
  recorded?: boolean
  /** A request a Waiting row opened this chat for (v1c E5). */
  focusRequestId?: string
  /** The background phase this turn launched, as the page follows it: its subagents' later news. */
  background?: BackgroundNews | null
  /**
   * Every request history holds, by id: one another turn shows (a subagent's request a background phase carried, asked
   * again on a later turn's stream) draws no second card from this turn's live frame.
   */
  heldRequests?: ReadonlySet<string>
  /** This tab's messages for its running turn (`POST …/steer`), by the live turn they went to. */
  steers?: readonly Steer[]
  /** The turn a `?turn=` link opened this chat at: marked, and the page scrolls to it. */
  linked?: boolean
}) {
  const { chatRefusal } = useSlots()
  const live = turn.live
  // Sent while the turn worked, once each by id: the saved rows, its stream's `steered` events, this tab's own sends.
  const steered = new Map<string, { text: string; queued?: boolean }>(
    [
      ...(turn.steered ?? []).map((m) => ({ id: m.id, text: m.content })),
      ...(live?.steered ?? []),
      ...(steers ?? []).filter((s) => s.turn === live?.id),
    ].map((s) => [s.id, s]),
  )
  const liveNow = live ? isLivePhase(live.phase) : false
  const userText = turn.user?.content ?? live?.userText ?? ''
  // The saved row once history has it (hydrated from `chat_message_files` by `list_messages`),
  // the live turn's own parts until then — so an attachment shows from the moment it is sent.
  const userFiles = turn.user
    ? Array.isArray(turn.user.file_parts)
      ? turn.user.file_parts
      : []
    : (live?.userFiles ?? [])
  const saved: ChatMessage[] = turn.replies
  const pending = turn.requests.filter((r) => r.status === 'pending')
  const liveRequest = live?.state.request
  const liveFrame =
    liveRequest &&
    !turn.requests.some((r) => r.id === liveRequest.id) &&
    !heldRequests?.has(liveRequest.id)
      ? liveRequest
      : undefined
  const liveText = live ? replyText(live.state) : ''
  // A harness session's approval joined to the call it is about, from the live stream (`codingEvents.ts`).
  const codingFor = (requestId: string): CodingApprovalView | undefined =>
    (live && codingApprovalFor(live.state.coding, requestId)) || undefined
  // What a harness turn did: from the live stream, and kept in memory once the registry forgets the turn (the
  // reply is saved) so its work log stays after it. Keyed by the turn's saved user message. A coding session's turn
  // this tab never saw shows the calls the server saved with its reply instead.
  const liveCoding = live?.state.coding
  const userMessageId = turn.user?.id
  const remembered = useRecalledCoding(userMessageId)
  useEffect(() => {
    if (userMessageId && liveCoding && hasCodingContent(liveCoding))
      rememberCoding(userMessageId, liveCoding)
  }, [userMessageId, liveCoding])
  const fromStream = liveCoding && hasCodingContent(liveCoding) ? liveCoding : remembered
  // The turn's timer row: from this tab's start to the end it saw (kept with the work log), else what history says.
  const clockKey = live?.userMessageId ?? userMessageId
  const clock = useRecalledClock(clockKey)
  // The moment the live phase changed: once it leaves running, when the turn ended.
  const phaseChangedAt = useFrozenNow(liveNow, live?.id).getTime()
  const time: TurnTime = liveNow
    ? 'running'
    : live
      ? live.phase === 'error'
        ? 'failed'
        : codingStopped(live)
          ? live.stopped
            ? 'stoppedHere'
            : 'stopped'
          : 'done'
      : (clock?.outcome ??
        (saved.some((m) => savedTurnError(m.metadata) || savedCodingTurnError(m.metadata))
          ? 'failed'
          : 'done'))
  const startedAt = live?.startedAt ?? clock?.startedAt
  // Picked up already running: its start here is not the turn's, so it shows no time.
  const partial = live ? live.operation === 'reattach' : !!clock?.partial
  // What this tab saw of the turn (else history), with what its subagents did after it (`shownCoding.ts`, the rule the
  // session's agent map reads too).
  const coding: CodingState | undefined = turnCoding({
    stream: fromStream,
    saved,
    fromHistory: !!harness && !routed,
    partial,
    news: background,
  })
  // A subagent of a turn that is over still works while its background phase runs.
  const subagentsLive = liveNow || !!background?.live
  // The reply is in and its background phase runs: how many of its subagents still work, for the timer row.
  const stillWorking =
    !liveNow && background?.live && coding
      ? Object.values(coding.subagents).filter((sub) =>
          ['running', 'asking'].includes(subagentPhase(sub, true)),
        ).length
      : undefined
  const liveEnd = live && !liveNow ? (now ?? phaseChangedAt) : undefined
  const endedAt = (clock?.startedAt === startedAt ? clock?.endedAt : undefined) ?? liveEnd
  const savedMs = saved.findLast((m) => typeof m.duration_ms === 'number')?.duration_ms ?? undefined
  // A coding turn: live, with a work log, or a coding session's reply saved with its time.
  const codingTurn = !routed && (!!live?.coding || !!coding || (!!harness && savedMs !== undefined))
  const turnMs = partial
    ? undefined
    : startedAt !== undefined && endedAt !== undefined
      ? endedAt - startedAt
      : savedMs
  const liveStart = live?.startedAt
  const liveOperation = live?.operation
  useEffect(() => {
    if (!clockKey || liveStart === undefined || !codingTurn) return
    rememberClock(clockKey, {
      startedAt: liveStart,
      endedAt: liveEnd,
      outcome: time === 'running' ? undefined : time,
      partial: liveOperation === 'reattach',
    })
  }, [clockKey, liveStart, liveEnd, liveOperation, time, codingTurn])
  const liveUsage = live ? usageFromMeta(live.state.usage) : null
  // A coding turn's reply is the server's to save (it stays attached until the registry forgets it): once history
  // holds it, the saved row shows it and the live block keeps only what history lacks, a failure's notice.
  const codingSaved = !!live?.coding && !liveNow && replySaved(liveText, saved)
  // A coding turn stopped here or elsewhere: its line stays beside whatever the server saved of it.
  const stoppedCoding = !!live && !liveNow && codingStopped(live)
  // no_reply has nothing to show but its notice (E5), which lives in this block too.
  const showLive =
    !routed &&
    !!live &&
    (liveNow ||
      live.phase === 'unsaved' ||
      live.phase === 'error' ||
      live.phase === 'no_reply' ||
      stoppedCoding ||
      (!saved.length && !!liveText) ||
      (!!live.coding && !codingSaved && !!liveText))
  const traceId = saved[saved.length - 1]?.trace_id ?? live?.state.traceId ?? null
  // EN-5: this tab saw the attempt end empty, so history's missing reply isn't a lost one.
  // Only the newest turn: Run again re-sends the chat's latest message, never an older one.
  const knownEmpty =
    !!routed &&
    latest &&
    !live &&
    !saved.length &&
    !!turn.user &&
    routed.endFor(turn.user.id)?.kind === 'empty'
  // A routed request is asked by the agent Open Runtime called (its execution's agent), not Open Runtime.
  const requestAgent = (r: HitlDto) => {
    const a =
      routed && r.execution.agent_id
        ? routed.agents?.find((x) => x.id === r.execution.agent_id)
        : undefined
    return a ? agentLabel(a) : agentName
  }
  // A resumed sub-agent that asks again sends a hitl frame with no agent (hitl/mod.rs:612-620):
  // it's the agent of the request being resumed.
  const frameAgent = routed
    ? (liveFrame?.agent ?? live?.state.awaiting?.agent ?? routed.resumedAsker ?? agentName)
    : agentName
  // An answered routed request with no reply yet (D3): its own notice replaces checking, E5 and
  // KnownEmpty, with Refresh status only. A live block shows its own notice instead.
  const resume = latest && !live ? (routed?.resume ?? null) : null
  // The routed attempt's own reply is in history, by its trace id. Without one (an older reply
  // may belong to an earlier attempt) the registry settles it on the baseline and forgets it.
  const ownSaved =
    !!live && !!live.state.traceId && saved.some((m) => m.trace_id === live.state.traceId)

  // Open while it runs, folded once it ends, unless the person chose; held open while it asks for an approval.
  const [foldChoice, setFoldChoice] = useState<boolean | null>(null)
  // A coding agent's pending approval whose call the work log has: a row in the call's place, not a card.
  const logMode = coding?.mode?.canonical ?? null
  const inLog = (id: string, origin: string | undefined, question: HitlDto['question']) => {
    if (!coding || !isCodingApproval(origin, question)) return null
    const view = codingApprovalFor(coding, id)
    return view?.tool ? view : null
  }
  const logApprovals = new Map<string, ReactNode>()
  const loggedRequests = new Set<string>()
  for (const r of pending) {
    const view = inLog(r.id, r.execution.origin, r.question)
    if (!view?.tool) continue
    loggedRequests.add(r.id)
    logApprovals.set(
      view.tool.id,
      <RequestCard
        key={r.id}
        id={`request-${r.id}`}
        request={r}
        agentName={requestAgent(r)}
        actions={handlers.requests}
        coding={view}
        inLog={{ mode: logMode }}
      />,
    )
  }
  const liveFrameView = liveFrame ? inLog(liveFrame.id, undefined, liveFrame.question) : null
  if (liveFrame && liveFrameView?.tool)
    logApprovals.set(
      liveFrameView.tool.id,
      <RequestCard
        key={liveFrame.id}
        id={`request-${liveFrame.id}`}
        frame={liveFrame}
        agentName={frameAgent}
        actions={handlers.requests}
        coding={liveFrameView}
        inLog={{ mode: logMode }}
      />,
    )
  // An answered one reads as its call's outcome in the log ("Declined npm"), so it has no receipt of its own.
  const answered = turn.requests.filter((r) => r.status !== 'pending')
  const receipts = answered.filter((r) => !inLog(r.id, r.execution.origin, r.question))
  const logCoding = coding
    ? withAnswers(coding, Object.fromEntries(answered.map((r) => [r.id, r.status])))
    : undefined
  // The text the turn ended on is its reply, below the fold; the rest of its text is in the log, between its calls. A
  // reply saved before the server kept where its calls came (`null`) shows whole, as before.
  const log = logCoding ? turnLog(logCoding, new Set(logApprovals.keys())) : null
  const answer = log?.placed ? (log.answer ?? '') : null
  const answerRow =
    answer === null
      ? undefined
      : saved.findLast(
          (m) => m.role === 'assistant' && !savedTurnError(m.metadata) && !!m.content.trim(),
        )?.id
  // A turn that ended on something other than a reply stays open, so its messages are not folded out of sight.
  const foldOpen = logApprovals.size > 0 || (foldChoice ?? (liveNow || answer === ''))

  // One card for a failed turn, live or saved, so settling the live turn into history changes nothing.
  const failureNotice = (
    error: ChatError,
    text: string,
    /** `at` is a saved row's time, read on click (a live trace is always fresh). */
    trace: { id: string; at?: string } | null,
    key?: string,
  ) => {
    const refusal = refusalOf(error, chatRefusal)
    // Run again would be refused the same way and the agent did nothing wrong: there is only the why to read, unless
    // the refusal says the agent just wasn't ready yet.
    const { actions, links } = refusal?.retry
      ? {
          actions: [{ label: copy.retry, onClick: handlers.runAgain, primary: true }],
          links: undefined,
        }
      : refusal
        ? { actions: [], links: undefined }
        : errorActions(error, text, agentId, handlers)
    return (
      <ErrorNotice
        key={key}
        error={error}
        refusal={refusal}
        harness={harness}
        actions={actions}
        links={
          <>
            {links}
            {trace ? (
              <Button
                type="button"
                variant="link"
                className={LINK_BUTTON}
                onClick={() =>
                  handlers.viewTrace(
                    trace.id,
                    !trace.at || (now ?? Date.now()) - Date.parse(trace.at) < tuning.TRACE_FRESH_MS,
                  )
                }
              >
                {copy.viewTrace}
              </Button>
            ) : null}
            {agentId &&
            error.certainty !== 'not-dispatched' &&
            !refusal &&
            !CODING_REFUSALS.has(error.key) ? (
              <Link
                to="/agents/$agentId"
                params={{ agentId }}
                search={{ tab: 'activity' }}
                className={LINK}
              >
                {copy.agentLogs}
              </Link>
            ) : null}
          </>
        }
      />
    )
  }

  const link = userMessageId ? <CopyTurnLink sessionId={sessionId} turnId={userMessageId} /> : null
  return (
    <div
      id={userMessageId ? `turn-${userMessageId}` : undefined}
      // Focusable only so a `?turn=` link can move focus here; the ring marks the linked turn.
      tabIndex={linked ? -1 : undefined}
      className={cn(
        'scroll-mt-6 space-y-3 outline-none',
        linked && 'rounded-lg ring-2 ring-primary/40 ring-offset-4 ring-offset-background',
      )}
      data-testid="turn"
      data-linked={linked || undefined}
    >
      {turn.boundary ? (
        <div className="text-center text-xs text-muted-foreground">{copy.earlierMessages}</div>
      ) : null}
      {userText || userFiles.length ? (
        <div className="flex justify-end">
          <div className="max-w-[85%] space-y-2 rounded-lg bg-muted px-3 py-2 text-sm whitespace-pre-wrap">
            {userText}
            <MessageAttachments
              files={userFiles}
              pending={!turn.user && !!live?.userFilesPending}
            />
            {(live?.phase === 'error' || live?.phase === 'not_started') &&
            live.error?.certainty === 'not-dispatched' ? (
              <div className="mt-1 text-xs text-destructive">{copy.notSent}</div>
            ) : null}
          </div>
        </div>
      ) : null}

      {/* A coding turn: how long it has worked, folding what it did (its work log) under the message. */}
      {codingTurn ? (
        <TurnTimer
          time={time}
          since={time === 'running' && !partial ? startedAt : undefined}
          ms={turnMs}
          now={now}
          open={foldOpen}
          onOpenChange={setFoldChoice}
          stillWorking={stillWorking}
        >
          {logCoding ? (
            <CodingActivity
              coding={logCoding}
              running={liveNow}
              subagentsLive={subagentsLive}
              approvals={logApprovals}
            />
          ) : null}
        </TurnTimer>
      ) : null}
      {[...steered].map(([id, s]) => (
        <div
          key={id}
          className="flex justify-end"
          data-testid={s.queued ? 'queued-message' : 'steered-message'}
        >
          <div className="max-w-[85%] rounded-lg bg-muted px-3 py-2 text-sm whitespace-pre-wrap">
            {s.text}
            <div className="mt-1 text-xs text-muted-foreground">
              {s.queued ? agentCopy.sendsAfterTurn : agentCopy.sentWhileWorking}
            </div>
          </div>
        </div>
      ))}

      {/* Replies and answered requests in the order they happened: a receipt sits where its
          question was asked, before the reply it unlocked (§6.8). */}
      {timeline(saved, receipts).map((item) => {
        if (item.kind === 'receipt')
          return (
            <RequestCard
              key={item.r.id}
              request={item.r}
              agentName={requestAgent(item.r)}
              actions={handlers.requests}
            />
          )
        const m = item.m
        // A turn that ended as failed is saved as such, so a reload shows the same card. While
        // this tab still shows the live error, that card already says it.
        const failure = savedTurnError(m.metadata)
        if (failure)
          return live?.phase === 'error'
            ? null
            : failureNotice(
                failure,
                userText,
                m.trace_id ? { id: m.trace_id, at: m.timestamp } : null,
                m.id,
              )
        // A coding turn's failure as the server saved it (`coding_agent.turn_error`): the same card the live turn showed
        // (not again while this tab still shows that one), after the reply it was saved with, if any. A row saved for the
        // failure alone has no text: it is the card, never an empty reply.
        const codingError = savedCodingTurnError(m.metadata)
        const codingFailure = (key: string) =>
          codingError && live?.phase !== 'error'
            ? failureNotice(
                codingError,
                userText,
                m.trace_id ? { id: m.trace_id, at: m.timestamp } : null,
                key,
              )
            : null
        if (codingError && !m.content.trim()) return codingFailure(m.id)
        if (routed)
          return (
            <RoutedSavedReply
              key={m.id}
              m={m}
              latest={latest}
              now={now}
              ctx={routed}
              handlers={handlers}
              link={link}
            />
          )
        const { text, stopped } = splitStopped(m)
        // A coding turn's reply row shows its answer: the rest of its text is in the work log, in order.
        const shown = answer !== null && m.id === answerRow ? answer : text
        const usage = usageFromMessage(m)
        const traceId = m.trace_id
        return (
          <div key={m.id} className="space-y-2">
            {/* A recorded chat's calls, which the server saves with each reply; a coding session's are in its work log. */}
            {recorded && !harness && m.role === 'assistant' ? (
              <RecordedCallsFor message={m} now={now} />
            ) : null}
            {shown ? <Markdown text={shown} /> : null}
            {stopped ? (
              <p className="text-xs text-muted-foreground">{copy.receivingStopped}</p>
            ) : null}
            <FileChips files={Array.isArray(m.file_parts) ? m.file_parts : []} />
            {latest && agentId && m.role === 'assistant' ? (
              <ReplyConnect agentId={agentId} text={text} />
            ) : null}
            {(() => {
              const steps = handlers.stepsFor?.(m.id)
              return steps?.length ? <StepChips steps={steps} live={false} /> : null
            })()}
            {/* Older turns show their footer on hover or focus; touch has no hover, so it stays visible there. */}
            <div
              className={cn(
                'flex flex-wrap items-center gap-2',
                !latest &&
                  'opacity-0 focus-within:opacity-100 hover:opacity-100 pointer-coarse:opacity-100',
              )}
            >
              <CopyReply text={text} />
              {link}
              {usage ? <UsageChip usage={usage} /> : null}
              {traceId ? (
                <Button
                  size="xs"
                  variant="ghost"
                  className={TOUCH}
                  onClick={() =>
                    handlers.viewTrace(
                      traceId,
                      (now ?? Date.now()) - Date.parse(m.timestamp) < tuning.TRACE_FRESH_MS,
                    )
                  }
                >
                  {copy.viewTrace}
                </Button>
              ) : null}
            </div>
            {codingFailure(`${m.id}-failure`)}
          </div>
        )
      })}

      {/* After what was already answered: an agent that asks again asks after its last answer. */}
      <PendingRequests
        requests={pending.filter((r) => !loggedRequests.has(r.id))}
        agentName={requestAgent}
        actions={handlers.requests}
        focusRequestId={focusRequestId}
        codingFor={codingFor}
      />
      {/* A request history doesn't have yet; Go to request targets the first card only. */}
      {liveFrame && !liveFrameView?.tool ? (
        <RequestCard
          id={`request-${liveFrame.id}`}
          frame={liveFrame}
          agentName={frameAgent}
          actions={handlers.requests}
          coding={codingFor(liveFrame.id)}
        />
      ) : null}

      {showLive && live ? (
        <div className="space-y-2">
          {/* Read from the moment this page subscribed: what came before is in the reply it saves. */}
          {live.operation === 'reattach' && liveNow ? (
            <p className="text-xs text-muted-foreground" data-testid="turn-reattached">
              {copy.turnReattached(harness ?? agentName)}
            </p>
          ) : null}
          {codingSaved ? null : (
            <>
              {live.state.steps.length ? (
                <StepChips steps={live.state.steps} live={liveNow} />
              ) : null}
              {(answer ?? liveText) ? <Markdown text={answer ?? liveText} live={liveNow} /> : null}
            </>
          )}
          {liveNow && live.coding ? (
            <LiveActivity
              live={live}
              harness={harness}
              asking={pending.length > 0 || !!liveRequest}
              now={now}
            />
          ) : liveNow && !liveText ? (
            <Waiting live={live} agentName={agentName} harness={harness} now={now} />
          ) : null}
          {live.idle && liveNow ? (
            <div className="flex flex-wrap items-center gap-2 text-sm text-muted-foreground">
              {copy.idleNotice}{' '}
              <Button size="xs" variant="outline" className={TOUCH} onClick={handlers.refresh}>
                {copy.refreshStatus}
              </Button>
            </div>
          ) : null}
          {/* A turn that stopped on a refusal says so below, which says more than "stopped". */}
          {stoppedCoding ? (
            coding && endingRefusal(coding) ? null : (
              <p className="text-xs text-muted-foreground" data-testid="turn-stopped">
                {copy.turnStopped}
              </p>
            )
          ) : live.phase === 'done' && live.stopped ? (
            <p className="text-xs text-muted-foreground">{copy.receivingStopped}</p>
          ) : null}
          {!liveNow && liveUsage && !codingSaved ? <UsageChip usage={liveUsage} /> : null}
          {live.phase === 'unsaved' && live.error ? (
            <ErrorNotice
              error={live.error}
              actions={
                live.error.certainty === 'unknown'
                  ? [
                      { label: copy.refreshStatus, onClick: handlers.refresh, primary: true },
                      { label: copy.saveAgain, onClick: handlers.saveAgain },
                      { label: copy.discardReply, onClick: handlers.discard },
                    ]
                  : [
                      { label: copy.saveAgain, onClick: handlers.saveAgain, primary: true },
                      { label: copy.discardReply, onClick: handlers.discard },
                    ]
              }
            />
          ) : null}
          {live.phase === 'error' && live.error
            ? failureNotice(live.error, live.userText, traceId ? { id: traceId } : null)
            : null}
          {live.phase === 'no_reply' ? (
            <ErrorNotice
              error={{ key: 'noReply', certainty: 'unknown' } as ChatError}
              actions={[
                { label: copy.refreshStatus, onClick: handlers.refresh, primary: true },
                { label: copy.runAgain, onClick: handlers.runAgain },
              ]}
            />
          ) : null}
        </div>
      ) : null}
      {coding && !liveNow && !routed ? (
        <RefusalEnd coding={coding} agent={harness ?? agentName} />
      ) : null}
      {/* A coding turn's facts about itself (`changes_incomplete`), in the server's words: quiet lines under the turn. */}
      {!routed && live?.state.coding.warnings.length ? (
        <ul className="space-y-1 text-xs text-muted-foreground" data-testid="turn-warnings">
          {keyed(live.state.coding.warnings, 'w').map((w) => (
            <li key={w.key}>{w.message}</li>
          ))}
        </ul>
      ) : null}

      {routed && live ? (
        <RoutedLive
          live={live}
          sessionId={sessionId}
          hasSaved={ownSaved}
          now={now}
          ctx={routed}
          handlers={handlers}
          tryAgain={handlers.tryAgain}
        />
      ) : null}
      {resume?.mayArrive ? (
        // Usually still on its way: a quiet pending row, like checking, not an error.
        <PendingRow
          text={copy.resumeWaiting}
          onRefresh={handlers.refresh}
          testId="resume-waiting"
        />
      ) : resume ? (
        <ErrorNotice
          error={
            {
              key: resume.agentLostTask ? 'routedAgentLostTask' : 'routedAnsweredNoReply',
              certainty: 'unknown',
            } as ChatError
          }
          actions={[{ label: copy.refreshStatus, onClick: handlers.refresh, primary: true }]}
        />
      ) : null}
      {knownEmpty && !resume ? <KnownEmpty onRunAgain={handlers.runAgain} /> : null}
      {latest && status === 'checking' && !knownEmpty && !resume ? (
        <PendingRow
          text={copy.checkingForReply}
          onRefresh={handlers.refresh}
          testId="checking-reply"
        />
      ) : null}
      {latest && status === 'unconfirmed' && !knownEmpty && !resume ? (
        <ErrorNotice
          error={{ key: 'noReply', certainty: 'unknown' } as ChatError}
          actions={[
            { label: copy.refreshStatus, onClick: handlers.refresh, primary: true },
            { label: copy.runAgain, onClick: handlers.runAgain },
          ]}
        />
      ) : null}
    </div>
  )
}

/**
 * Memoised: the page re-renders on its status clock (and on every live frame); a turn re-renders only when its
 * own props change, and a live turn's elapsed time ticks inside `Waiting` / `RoutedStatusLine` / `TurnTimer` /
 * `LiveActivity` alone.
 */
export const TurnView = memo(TurnViewBody)

/** A reply that is usually still on its way (checking, or after an answer): quiet, not an error. */
function PendingRow({
  text,
  onRefresh,
  testId,
}: {
  text: string
  onRefresh(): void
  testId: string
}) {
  return (
    <div
      className="flex flex-wrap items-center gap-2 text-sm text-muted-foreground"
      data-testid={testId}
    >
      <Loader2 className="size-4 animate-spin motion-reduce:animate-none" aria-hidden /> {text}{' '}
      <Button size="xs" variant="outline" className={TOUCH} onClick={onRefresh}>
        {copy.refreshStatus}
      </Button>
    </div>
  )
}
