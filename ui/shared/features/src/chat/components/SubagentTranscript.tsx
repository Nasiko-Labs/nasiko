/**
 * One subagent's whole conversation, as its harness keeps it in the session's sandbox (`GET …/subagents/{id}/transcript`):
 * what it was sent, what it said, and each tool call with its input and what came back, masked and cut by the server.
 * Read when opened; a sleeping session's sandbox can't be read, so it offers Wake (the session's own `…/wake`), then reads
 * again until the sandbox runs; one already starting is waited for the same way, with nothing to press. Either wait
 * stops after `TRANSCRIPT_WAIT_MAX_MS`, with Try again. Agent text goes through `Markdown` (sanitized, images as links),
 * tool text stays plain.
 */
import {
  ChevronLeft,
  ChevronRight,
  CircleCheck,
  CircleDashed,
  CircleX,
  Loader2,
} from 'lucide-react'
import { useEffect, useRef, useState, type ReactNode } from 'react'
import { Button } from '@nasiko/ui/primitives/button'
import {
  Collapsible,
  CollapsibleContent,
  CollapsibleTrigger,
} from '@nasiko/ui/primitives/collapsible'
import { cn } from '@nasiko/ui/lib/utils'
import { announce } from '../announce'
import { useCodingSession, useSubagentTranscript, useWakeSession } from '../coding/api'
import { sessionLimitWords } from '../coding/session'
import type { TranscriptEntry } from '../coding/types'
import { agentCopy, transcriptIssue, type TranscriptIssue } from '../coding/agentCopy'
import { keyed } from '../keyed'
import { agentTuning } from '../coding/agentTuning'
import { Markdown } from './Markdown'

type Call = NonNullable<TranscriptEntry['tool_calls']>[number]

const ISSUE_WORDS: Record<Exclude<TranscriptIssue, 'asleep'>, string> = {
  starting: agentCopy.agentMap.transcriptStarting,
  unavailable: agentCopy.agentMap.transcriptUnavailable,
  missing: agentCopy.agentMap.transcriptMissing,
  tooLarge: agentCopy.agentMap.transcriptTooLarge,
  failed: agentCopy.agentMap.transcriptFailed,
}

export function SubagentTranscript({
  sessionId,
  subagentId,
  title,
  onBack,
  closeButton,
  roomy = false,
}: {
  sessionId: string
  subagentId: string
  title: string
  onBack(): void
  /** The anchored agent map's close button, at the header's end. */
  closeButton?: ReactNode
  /** In the overlay: larger type and more room. */
  roomy?: boolean
}) {
  const headingRef = useRef<HTMLHeadingElement>(null)
  useEffect(() => {
    const el = headingRef.current
    const map = el?.closest('[data-testid="agent-map"]')
    const active = document.activeElement
    if (el && (!active || active === document.body || (map && map.contains(active)))) el.focus()
  }, [])
  /** Waiting for the sandbox to run, read again meanwhile: woken from here, or found starting. */
  const [waiting, setWaiting] = useState<'woke' | 'starting' | null>(null)
  /** The wait went on too long: no more reads until Try again. */
  const [gaveUp, setGaveUp] = useState(false)
  const read = useSubagentTranscript(
    sessionId,
    subagentId,
    waiting && !gaveUp ? agentTuning.TRANSCRIPT_WAKE_POLL_MS : false,
  )
  const issue = read.isError ? transcriptIssue(read.error) : null
  // A wake is answered before the start runs: the session says when that start failed, and why.
  const [wokeAt, setWokeAt] = useState(0)
  const [startError, setStartError] = useState<string | null>(null)
  const session = useCodingSession(
    sessionId,
    waiting === 'woke' && !gaveUp,
    agentTuning.TRANSCRIPT_WAKE_POLL_MS,
  )
  if (waiting === 'woke' && session.dataUpdatedAt > wokeAt && session.data?.last_start_error) {
    setWaiting(null)
    setStartError(session.data.last_start_error)
  }
  // A failed start can leave the row `starting`: that one isn't waited for.
  if (!waiting && !startError && issue === 'starting') setWaiting('starting')
  // It runs (or refused for another reason, or went back to sleep before it started): the wait is over.
  const stillWaiting = issue === 'starting' || (waiting === 'woke' && issue === 'asleep')
  if (waiting && !stillWaiting && !read.isPending) {
    setWaiting(null)
    setGaveUp(false)
  }
  useEffect(() => {
    if (!waiting || gaveUp) return
    const timer = setTimeout(() => setGaveUp(true), agentTuning.TRANSCRIPT_WAIT_MAX_MS)
    return () => clearTimeout(timer)
  }, [waiting, gaveUp])
  const wake = useWakeSession(sessionId)
  const onWake = () => {
    setStartError(null)
    wake.mutate(undefined, {
      onSuccess: () => {
        setWokeAt(Date.now())
        setWaiting('woke')
        setGaveUp(false)
        void read.refetch()
      },
      onError: () => announce(agentCopy.agentMap.wakeFailed),
    })
  }
  const tryAgain = () => {
    setGaveUp(false)
    void read.refetch()
  }
  return (
    <div className="flex min-h-0 flex-1 flex-col" data-testid="subagent-transcript">
      <div className="flex items-center justify-between gap-2 border-b border-border px-1.5 py-1.5">
        <Button
          type="button"
          size="sm"
          variant="ghost"
          className="max-w-full min-w-0 pointer-coarse:min-h-11"
          onClick={onBack}
        >
          <ChevronLeft aria-hidden />
          <span className="truncate">{agentCopy.agentMap.backTo(title)}</span>
        </Button>
        {closeButton}
      </div>
      <div
        className={cn(
          'min-h-0 flex-1 overflow-y-auto overscroll-contain',
          roomy ? 'space-y-4 px-6 py-5' : 'space-y-3 px-3 py-2.5',
        )}
        data-slot="agent-map-body"
      >
        <h2
          ref={headingRef}
          tabIndex={-1}
          className={cn('font-semibold break-words outline-none', roomy ? 'text-lg' : 'text-sm')}
        >
          {agentCopy.agentMap.transcriptOf(title)}
        </h2>
        {waiting && gaveUp ? (
          <div className="space-y-2" data-testid="transcript-not-yet">
            <p className="text-xs text-muted-foreground">{agentCopy.agentMap.transcriptNotYet}</p>
            <Button
              type="button"
              size="sm"
              variant="outline"
              className="pointer-coarse:min-h-11"
              onClick={tryAgain}
            >
              {agentCopy.agentMap.retry}
            </Button>
          </div>
        ) : read.isPending || waiting ? (
          <p
            className="flex items-center gap-2 text-xs text-muted-foreground"
            data-testid="transcript-waiting"
          >
            <Loader2 aria-hidden className="size-3.5 animate-spin motion-reduce:animate-none" />
            {waiting === 'woke'
              ? agentCopy.agentMap.transcriptWaking
              : waiting === 'starting'
                ? agentCopy.agentMap.transcriptStarting
                : agentCopy.agentMap.transcriptLoading}
          </p>
        ) : issue === 'asleep' || (startError && issue === 'starting') ? (
          <div className="space-y-2" data-testid="transcript-asleep">
            <p className="text-xs text-muted-foreground">{agentCopy.agentMap.transcriptAsleep}</p>
            <Button
              type="button"
              size="sm"
              variant="outline"
              className="pointer-coarse:min-h-11"
              disabled={wake.isPending}
              onClick={onWake}
            >
              {wake.isPending ? agentCopy.agentMap.transcriptWaking : agentCopy.agentMap.wake}
            </Button>
            {wake.isError ? (
              <p className="text-xs text-muted-foreground">{agentCopy.agentMap.wakeFailed}</p>
            ) : null}
            {startError ? (
              <p className="text-xs text-destructive">
                {startError === 'session_limit' ? sessionLimitWords : agentCopy.agentMap.wakeFailed}
              </p>
            ) : null}
          </div>
        ) : issue ? (
          <div className="space-y-2" data-testid="transcript-error">
            <p className="text-xs text-muted-foreground">{ISSUE_WORDS[issue]}</p>
            {issue === 'failed' ? (
              <Button
                type="button"
                size="sm"
                variant="outline"
                className="pointer-coarse:min-h-11"
                onClick={() => void read.refetch()}
              >
                {agentCopy.agentMap.retry}
              </Button>
            ) : null}
          </div>
        ) : read.data && read.data.entries.length ? (
          <>
            <ol className="space-y-3" aria-label={agentCopy.agentMap.transcriptOf(title)}>
              {keyed(read.data.entries, 'e').map((entry) => (
                <li
                  key={entry.key}
                  className="space-y-1"
                  data-testid="transcript-entry"
                  data-role={entry.role}
                >
                  <p className="text-xs font-medium text-muted-foreground">
                    {entry.role === 'user' ? agentCopy.agentMap.sentToIt : title}
                  </p>
                  {entry.text ? <Markdown text={entry.text} /> : null}
                  {entry.tool_calls?.length ? (
                    <ul className="space-y-0.5">
                      {keyed(entry.tool_calls, 'c').map((call) => (
                        <li key={call.key}>
                          <TranscriptCall call={call} />
                        </li>
                      ))}
                    </ul>
                  ) : null}
                </li>
              ))}
            </ol>
            {read.data.truncated ? (
              <p className="text-xs text-muted-foreground">
                {agentCopy.agentMap.transcriptTruncated}
              </p>
            ) : null}
          </>
        ) : (
          <p className="text-xs text-muted-foreground">{agentCopy.agentMap.transcriptEmpty}</p>
        )}
      </div>
    </div>
  )
}

const CALL_ICON = {
  completed: { icon: CircleCheck, className: 'text-success' },
  failed: { icon: CircleX, className: 'text-destructive' },
  pending: { icon: CircleDashed, className: 'text-muted-foreground' },
} as const

/** A call in the transcript: its status, name and input on one line, opening onto its input and what came back. */
function TranscriptCall({ call }: { call: Call }) {
  const status = call.status && Object.hasOwn(CALL_ICON, call.status) ? call.status : 'pending'
  const { icon: Icon, className } = CALL_ICON[status as keyof typeof CALL_ICON]
  const words = agentCopy.agentMap.callStatus[status] ?? agentCopy.agentMap.callStatus.pending
  return (
    <Collapsible className="text-sm" data-testid="transcript-call" data-status={status}>
      <CollapsibleTrigger
        render={
          <Button
            variant="ghost"
            className="group/row h-auto min-h-8 w-full justify-start gap-2 rounded-md px-2 py-1 text-left font-normal pointer-coarse:min-h-11"
          />
        }
      >
        <Icon aria-hidden className={cn('size-4 shrink-0', className)} />
        <span className="sr-only">{words}</span>
        <span className="shrink-0 font-mono text-code">{call.name}</span>
        {call.input_summary ? (
          <span className="min-w-0 flex-1 truncate font-mono text-xs text-muted-foreground">
            {call.input_summary}
          </span>
        ) : (
          <span className="flex-1" />
        )}
        <ChevronRight
          aria-hidden
          className="size-4 shrink-0 text-muted-foreground transition-transform group-data-panel-open/row:rotate-90 motion-reduce:transition-none"
        />
      </CollapsibleTrigger>
      <CollapsibleContent>
        <div className="ml-6 space-y-2 py-1">
          {call.input_summary ? (
            <CallText label={agentCopy.agentMap.callInput} text={call.input_summary} />
          ) : null}
          {call.output_summary ? (
            <CallText label={agentCopy.agentMap.callOutput} text={call.output_summary} />
          ) : null}
        </div>
      </CollapsibleContent>
    </Collapsible>
  )
}

function CallText({ label, text }: { label: string; text: string }) {
  return (
    <div className="space-y-0.5">
      <p className="text-xs font-medium text-muted-foreground">{label}</p>
      <pre className="max-h-40 overflow-auto rounded-md bg-muted p-2 font-mono text-xs break-words whitespace-pre-wrap">
        {text}
      </pre>
    </div>
  )
}
