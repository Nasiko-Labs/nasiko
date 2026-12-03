/**
 * One turn, top to bottom (plan §7.4, DS1): user message → saved replies and answered requests →
 * pending request → reply → file chips → activity → footer (Copy · usage · View trace) → notices.
 * Each notice has one primary action.
 * The transcript is a plain region: nothing here is a live region; StatusAnnouncer speaks (§8.1).
 */
import { ChevronDown, ChevronUp, FileDown, Loader2, Wrench } from 'lucide-react'
import { memo, useEffect, useId, useState } from 'react'
import { Link } from '@tanstack/react-router'
import { Button, asButton } from '@nasiko/ui/primitives/button'
import { apiUrl } from '@nasiko/data-access/client'
import { fmtLatency } from '@nasiko/ui/lib/format'
import { cn } from '@nasiko/ui/lib/utils'
import { useSlots } from '@nasiko/app-core/edition/edition-context'
import { replyText, type Step } from '../a2aReducer'
import { copy, type ErrorKey } from '../copy'
import { refusalOf, savedTurnError, type ChatError } from '../errors'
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
import { CopyReply, ErrorNotice, UsageChip, type NoticeAction } from './turnParts'
import { LINK, LINK_BUTTON, STEP_CHIP, TOUCH } from './turnStyles'
import { RecordedCallsFor } from './RecordedCalls'
import { StepIcon } from './StepIcon'
import { RequestCard, type RequestActions } from './RequestCard'
import { CodingActivity } from './CodingActivity'
import {
  codingApprovalFor,
  hasCodingContent,
  type CodingApprovalView,
  type CodingState,
} from '../codingEvents'
import { rememberCoding, useRecalledCoding } from '../codingMemory'
import { ReplyConnect } from './AgentApps'
import { useNow } from '../hooks'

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
        <StepIcon status={step.status} /> <span className="truncate">{step.name}</span>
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

/** The only direct part that ticks each second: its elapsed time. */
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
  return (
    <div className="flex items-center gap-2 text-sm text-muted-foreground">
      <Loader2 className="size-4 animate-spin motion-reduce:animate-none" aria-hidden /> {label}
      {secs * 1000 >= tuning.SLOW_MS ? (
        <span className="tabular-nums">{copy.elapsed(secs)}</span>
      ) : null}
      {secs * 1000 >= tuning.LONG_MS ? <span>{copy.phaseStillWorking}</span> : null}
    </div>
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
   * replies (`harness`) show theirs the same way, so a turn's calls outlast its live block.
   */
  recorded?: boolean
  /** A request a Waiting row opened this chat for (v1c E5). */
  focusRequestId?: string
}) {
  const { chatRefusal } = useSlots()
  const live = turn.live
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
    liveRequest && !turn.requests.some((r) => r.id === liveRequest.id) ? liveRequest : undefined
  const liveText = live ? replyText(live.state) : ''
  // A harness session's approval joined to the call it is about, from the live stream (`codingEvents.ts`).
  const codingFor = (requestId: string): CodingApprovalView | undefined =>
    (live && codingApprovalFor(live.state.coding, requestId)) || undefined
  // What a harness turn did: from the live stream, and kept in memory once the registry forgets the turn (the
  // reply is saved) so the tool list, changed files and summary stay after it. Keyed by the turn's saved user message.
  const liveCoding = live?.state.coding
  const userMessageId = turn.user?.id
  const remembered = useRecalledCoding(userMessageId)
  useEffect(() => {
    if (userMessageId && liveCoding && hasCodingContent(liveCoding))
      rememberCoding(userMessageId, liveCoding)
  }, [userMessageId, liveCoding])
  const coding: CodingState | undefined =
    liveCoding && hasCodingContent(liveCoding) ? liveCoding : remembered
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

  return (
    <div className="space-y-3" data-testid="turn">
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

      {coding ? <CodingActivity coding={coding} turnOver={!liveNow} /> : null}

      {/* Replies and answered requests in the order they happened: a receipt sits where its
          question was asked, before the reply it unlocked (§6.8). */}
      {timeline(
        saved,
        turn.requests.filter((r) => r.status !== 'pending'),
      ).map((item) => {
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
        if (routed)
          return (
            <RoutedSavedReply
              key={m.id}
              m={m}
              latest={latest}
              now={now}
              ctx={routed}
              handlers={handlers}
            />
          )
        const { text, stopped } = splitStopped(m)
        const usage = usageFromMessage(m)
        const traceId = m.trace_id
        return (
          <div key={m.id} className="space-y-2">
            {/* A recorded chat's calls, and a coding session's, which the server saves with each reply. */}
            {/* A coding turn's activity this tab still holds (CodingActivity) says more: the saved calls show after a reload. */}
            {(recorded || (!!harness && !coding)) && m.role === 'assistant' ? (
              <RecordedCallsFor message={m} now={now} />
            ) : null}
            <Markdown text={text} />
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
          </div>
        )
      })}

      {/* After what was already answered: an agent that asks again asks after its last answer. */}
      <PendingRequests
        requests={pending}
        agentName={requestAgent}
        actions={handlers.requests}
        focusRequestId={focusRequestId}
        codingFor={codingFor}
      />
      {/* A request history doesn't have yet; Go to request targets the first card only. */}
      {liveFrame ? (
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
              {liveText ? <Markdown text={liveText} live={liveNow} /> : null}
            </>
          )}
          {liveNow && !liveText ? (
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
          {stoppedCoding ? (
            <p className="text-xs text-muted-foreground" data-testid="turn-stopped">
              {copy.turnStopped}
            </p>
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
 * own props change, and a live turn's elapsed time ticks inside `Waiting` / `RoutedStatusLine` alone.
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
