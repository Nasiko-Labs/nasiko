/**
 * Pieces shared by the direct and routed turn views (plan §7.4; v1b §5.5-§5.7): the usage chip,
 * Copy, the live waiting line, and the error notice with its one primary action.
 */
import { Check, ChevronRight, CircleAlert, Copy, Info, Loader2 } from 'lucide-react'
import { useRouter } from '@tanstack/react-router'
import { useEffect, useRef, useState, type RefObject } from 'react'
import { Button } from '@nasiko/ui/primitives/button'
import {
  Collapsible,
  CollapsibleContent,
  CollapsibleTrigger,
} from '@nasiko/ui/primitives/collapsible'
import { Tooltip, TooltipContent, TooltipTrigger } from '@nasiko/ui/primitives/tooltip'
import { fmtCostPerOp, fmtLatency, fmtTokens } from '@nasiko/ui/lib/format'
import { useCopy } from '@nasiko/ui/lib/useCopy'
import { cn } from '@nasiko/ui/lib/utils'
import { copy } from '../copy'
import { docAnchor } from '../copyDetails'
import { tuning } from '../tuning'
import type { ChatRefusal } from '@nasiko/app-core/edition/edition'
import { errorWords, type ChatError } from '../errors'
import type { TurnUsage } from '../format'
import { DISCLOSE, TOUCH } from './turnStyles'

export function UsageChip({ usage }: { usage: TurnUsage }) {
  const parts = [
    usage.tokens !== null
      ? copy.tokens(`${usage.estimated ? '~' : ''}${fmtTokens(usage.tokens)}`)
      : null,
    usage.durationMs !== null ? fmtLatency(usage.durationMs) : null,
    usage.cost !== null && usage.cost > 0
      ? `${usage.estimated ? '~' : ''}${fmtCostPerOp(usage.cost)}`
      : null,
  ].filter(Boolean)
  if (!parts.length) return null
  const detail = [
    usage.inputTokens !== null ? `${usage.inputTokens} in` : null,
    usage.outputTokens !== null ? `${usage.outputTokens} out` : null,
    usage.model,
  ]
    .filter(Boolean)
    .join(' · ')
  return (
    <Tooltip>
      <TooltipTrigger
        render={
          <span
            // eslint-disable-next-line jsx-a11y/no-noninteractive-tabindex -- focusable only so keyboard users can open the detail tooltip; it has no action, so no button role
            tabIndex={detail ? 0 : undefined}
            className="rounded-md border border-border px-1.5 py-0.5 text-xs text-muted-foreground tabular-nums"
            data-testid="usage-chip"
          />
        }
      >
        {parts.join(' · ')}
      </TooltipTrigger>
      {detail ? <TooltipContent>{detail}</TooltipContent> : null}
    </Tooltip>
  )
}

/** Whether `ref`'s text is cut off, kept current as the box resizes or the text changes. */
function useIsCut(ref: RefObject<HTMLElement | null>, text: string): boolean {
  const [cut, setCut] = useState(false)
  useEffect(() => {
    const el = ref.current
    if (!el) return
    const check = () => setCut(el.scrollWidth > el.clientWidth)
    check()
    if (typeof ResizeObserver !== 'function') return
    const ro = new ResizeObserver(check)
    ro.observe(el)
    return () => ro.disconnect()
  }, [ref, text])
  return cut
}

/** One line of the waiting status: ellipsized when the row is narrow, the full text on hover or focus then. */
function TruncatedText({ text, className }: { text: string; className?: string }) {
  const ref = useRef<HTMLSpanElement>(null)
  const cut = useIsCut(ref, text)
  return (
    <Tooltip disabled={!cut}>
      <TooltipTrigger
        render={
          <span
            ref={ref}
            // eslint-disable-next-line jsx-a11y/no-noninteractive-tabindex -- focusable only while cut off, so keyboard users can read the full text; it has no action, so no button role
            tabIndex={cut ? 0 : undefined}
            className={cn('min-w-0 truncate', className)}
          />
        }
      >
        {text}
      </TooltipTrigger>
      <TooltipContent className="max-w-xs">{text}</TooltipContent>
    </Tooltip>
  )
}

/**
 * The live "waiting" line under a turn: spinner, what is happening, the elapsed time once slow and the
 * still-working badge once long. One line; the texts ellipsize instead of wrapping into narrow columns.
 */
export function WaitingLine({
  label,
  secs,
  testId,
}: {
  label: string
  secs: number
  testId?: string
}) {
  return (
    <div
      className="flex min-w-0 items-center gap-2 text-sm text-muted-foreground"
      data-testid={testId}
    >
      <Loader2 className="size-4 shrink-0 animate-spin motion-reduce:animate-none" aria-hidden />
      <TruncatedText text={label} />
      {secs * 1000 >= tuning.SLOW_MS ? (
        <span className="shrink-0 tabular-nums">{copy.elapsed(secs)}</span>
      ) : null}
      {secs * 1000 >= tuning.LONG_MS ? (
        <Tooltip>
          <TooltipTrigger
            // A neutral status tag (reassurance, not a warning), plus an info icon and help cursor so the tooltip is discoverable. Focusable only so keyboard users can
            // open the detail tooltip; it has no action, so no button role.
            render={
              <span
                // eslint-disable-next-line jsx-a11y/no-noninteractive-tabindex -- see above
                tabIndex={0}
                className="inline-flex shrink-0 cursor-help items-center gap-1 rounded-sm border border-border bg-muted px-1.5 text-xs leading-5 font-medium text-muted-foreground focus-visible:ring-2 focus-visible:ring-ring focus-visible:outline-none"
              />
            }
          >
            {copy.phaseStillWorking}
            {/* Says the badge has more to read on hover or focus. */}
            <Info className="size-3" aria-hidden />
            <span className="sr-only">. {copy.phaseStillWorkingDetail}</span>
          </TooltipTrigger>
          <TooltipContent className="max-w-xs">{copy.phaseStillWorkingDetail}</TooltipContent>
        </Tooltip>
      ) : null}
    </div>
  )
}

/** Copy on a reply's footer. */
export function CopyReply({ text }: { text: string }) {
  return <CopyText text={text} label={copy.copyReply} size="xs" variant="ghost" />
}

/** Copy link on a saved reply's footer: `/chat/<id>?turn=<user message id>`, which opens the chat at this turn. */
export function CopyTurnLink({ sessionId, turnId }: { sessionId: string; turnId: string }) {
  const router = useRouter()
  const { href } = router.buildLocation({
    to: '/chat/$sessionId',
    params: { sessionId },
    search: { turn: turnId },
  })
  return (
    <CopyText
      text={new URL(href, window.location.origin).toString()}
      label={copy.copyLink}
      size="xs"
      variant="ghost"
    />
  )
}

export type NoticeAction = { label: string; onClick: () => void; primary?: boolean }

/** `details`: routed notices add Copy details (phase, ids, codes) and their doc anchor (v1b §5.6). */
export function ErrorNotice({
  error,
  actions,
  links,
  details,
  refusal,
  harness,
}: {
  error: ChatError
  actions: NoticeAction[]
  links?: React.ReactNode
  details?: string
  /** A layer's words for a failure it recognises (the `chatRefusal` slot), in place of the key's. */
  refusal?: ChatRefusal | null
  /** A coding session's harness, by its display name, for the words that name it (`errorWords`). */
  harness?: string
}) {
  const c = refusal ?? errorWords(error, harness)
  // The server's reason is the notice's second line (NAS-1624): it says what went wrong when the key's words can't.
  // A layer's refusal words already say it, so its detail stays under Details.
  const said = refusal ? refusal.detail : error.serverDetail
  const inline = refusal ? null : error.serverDetail
  const detail = [
    said ? copy.serverSaid(said) : null,
    error.status ? `HTTP ${error.status}` : null,
    error.rpcCode ? `code ${error.rpcCode}` : null,
  ]
    .filter(Boolean)
    .join(' · ')
  return (
    <div
      className="space-y-1.5 rounded-md border border-destructive/30 bg-destructive/5 px-3 py-2 text-sm"
      data-testid="error-notice"
    >
      <div className="flex items-start gap-2">
        <CircleAlert className="mt-0.5 size-4 text-destructive" aria-hidden />
        <div>
          <div className="font-medium">{c.problem}</div>
          {inline ? (
            <div className="break-words" data-testid="error-notice-reason">
              {copy.serverSaid(inline)}
            </div>
          ) : null}
          <div className="text-muted-foreground">
            {c.cause} {c.action}
          </div>
        </div>
      </div>
      <div className="flex flex-wrap items-center gap-2">
        {actions.map((a) => (
          <Button
            key={a.label}
            size="sm"
            className={TOUCH}
            variant={a.primary ? 'default' : 'outline'}
            onClick={a.onClick}
          >
            {a.label}
          </Button>
        ))}
        {links}
        {details ? <CopyText text={details} label={copy.copyDetails} /> : null}
      </div>
      {details ? <p className="text-xs text-muted-foreground">{docAnchor(error.key)}</p> : null}
      {detail ? (
        <Collapsible className="text-xs text-muted-foreground">
          <CollapsibleTrigger
            render={<Button variant="ghost" size="xs" className={cn(DISCLOSE, TOUCH)} />}
          >
            <ChevronRight aria-hidden />
            {copy.details}
          </CollapsibleTrigger>
          {/* Mounted while closed (hidden), as the native details element it replaces was: the text is findable once opened, never refetched. */}
          <CollapsibleContent keepMounted className="mt-1 flex items-center gap-2">
            <span className="break-all">{detail}</span>
            <CopyReply text={detail} />
          </CollapsibleContent>
        </Collapsible>
      ) : null}
    </div>
  )
}

/** A Copy button for any text, labelled for what it copies (Copy on a reply, Copy details on a notice). */
export function CopyText({
  text,
  label,
  size = 'sm',
  variant = 'outline',
}: {
  text: string
  label: string
  size?: 'xs' | 'sm'
  variant?: 'ghost' | 'outline'
}) {
  const [state, onCopy] = useCopy(text)
  return (
    <Button size={size} variant={variant} className={TOUCH} onClick={() => void onCopy()}>
      {state === 'copied' ? <Check aria-hidden /> : <Copy aria-hidden />}{' '}
      {state === 'copied' ? copy.copied : state === 'failed' ? copy.copyFailed : label}
    </Button>
  )
}
