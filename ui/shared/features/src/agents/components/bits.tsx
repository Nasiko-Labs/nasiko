/**
 * Small shared pieces for the agent pages: status badge (copy controls live in
 * components/shared/copy-button), error note, first-run steps, monogram, "Learn more" link,
 * and `Section` (the shared `Panel`, named by its heading).
 */
import { useSlots } from '@nasiko/app-core/edition/edition-context'
import { Link, type HistoryState } from '@tanstack/react-router'
import { ChevronRight, ExternalLink, MessagesSquare, RotateCw } from 'lucide-react'
import { useEffect, useId, useRef, useState, type ReactNode } from 'react'
import { Badge } from '@nasiko/ui/primitives/badge'
import { Button, asButton } from '@nasiko/ui/primitives/button'
import {
  Collapsible,
  CollapsibleContent,
  CollapsibleTrigger,
} from '@nasiko/ui/primitives/collapsible'
import { Tooltip, TooltipContent, TooltipTrigger } from '@nasiko/ui/primitives/tooltip'
import { CopyButton } from '@nasiko/ui/composites/copy-button'
import { Panel } from '@nasiko/ui/composites/panel'
import { TopBar } from '@nasiko/app-core/shell/TopBar'
import { PageHeader } from '@nasiko/ui/composites/page-header'
import { SectionNav } from '@nasiko/app-core/shell/section-nav'
import { cn } from '@nasiko/ui/lib/utils'
import { firstRunCommands } from '../format'
import { copy, DOCS, errorCopy, type ErrorContext } from '../copy'
import { safeImageUrl } from '../normalize'
import { STATUS, statusTooltip, type DisplayStatus } from '../status'

/** Text plus colour, never a colour dot alone (plan §6.1). */
export function StatusBadge({
  display,
  raw,
  className,
}: {
  display: DisplayStatus
  raw?: string | null
  className?: string
}) {
  const info = STATUS[display]
  // A layer whose plan meters compute names a parked agent its own way (edition `useParkedWords`).
  const parked = useSlots().useParkedWords()
  const label = display === 'parked' && parked ? parked.label : info.label
  return (
    <Tooltip>
      <TooltipTrigger
        render={<Badge variant={info.tone} className={className} data-status={display} />}
      >
        {label}
      </TooltipTrigger>
      <TooltipContent>{statusTooltip(display, raw)}</TooltipContent>
    </Tooltip>
  )
}

/** A command line with its copy button; the CLI note reminds which cluster it runs against. */
export function CliCommand({ command, note = true }: { command: string; note?: boolean }) {
  return (
    <div className="space-y-1">
      <CopyButton text={command} label={copy.copyCommand(command)} showText />
      {note ? <p className="text-xs text-muted-foreground">{copy.cliNote}</p> : null}
    </div>
  )
}

/** Our copy first; the server's own text behind "Details" (plan §6.4). `onRetry` for a failed read. */
export function ErrorNote({
  error,
  context,
  className,
  onRetry,
}: {
  error: unknown
  context?: ErrorContext
  className?: string
  onRetry?: () => void
}) {
  const { message, detail } = errorCopy(error, context)
  return (
    <div role="alert" className={cn('text-sm text-destructive', className)}>
      <span>{message}</span>
      {onRetry ? (
        <Button size="sm" variant="outline" className="ml-2 h-7" onClick={onRetry}>
          <RotateCw className="size-3.5" aria-hidden /> {copy.retry}
        </Button>
      ) : null}
      {detail ? (
        <Collapsible className="mt-1 text-xs text-muted-foreground">
          <CollapsibleTrigger
            render={
              <Button
                variant="link"
                size="sm"
                className="group h-auto gap-0.5 p-0 text-xs text-muted-foreground"
              />
            }
          >
            <ChevronRight
              className="size-3 transition-transform group-data-panel-open:rotate-90"
              aria-hidden
            />
            {copy.details}
          </CollapsibleTrigger>
          {/* Mounted while closed (hidden), like the native disclosure it replaced: the server's text stays in the document. */}
          <CollapsibleContent keepMounted className="whitespace-pre-wrap data-closed:hidden">
            {detail}
          </CollapsibleContent>
        </Collapsible>
      ) : null}
    </div>
  )
}

export function FirstRunSteps({
  origin = globalThis.location?.origin ?? '<server-url>',
}: {
  origin?: string
}) {
  const cmds = firstRunCommands(origin)
  return (
    <div className="space-y-3 text-sm">
      <p className="text-muted-foreground">{copy.firstRunIntro}</p>
      <ol className="space-y-2">
        {cmds.map((c, i) => (
          <li key={c} className="flex flex-wrap items-center gap-2">
            <span className="text-muted-foreground">
              {i + 1}. {copy.firstRunSteps[i]}
            </span>
            <CopyButton text={c} label={copy.copyCommand(c)} showText />
          </li>
        ))}
      </ol>
      <LearnMore href="lifecycle" />
    </div>
  )
}

export function LearnMore({ href }: { href: keyof typeof DOCS }) {
  return (
    <a
      href={DOCS[href]}
      target="_blank"
      rel="noreferrer"
      className="inline-flex items-center gap-1 text-xs text-muted-foreground underline-offset-4 hover:text-foreground hover:underline"
    >
      {copy.learnMore} <ExternalLink className="size-3" aria-hidden />
    </a>
  )
}

/**
 * Icon (https, or a base64 image stored with the row; no referrer: no mixed content, and a
 * plain-http tracking host is refused) with a monogram fallback when it's missing or fails.
 */
export function AgentMark({
  name,
  iconUrl,
  size = 40,
  className,
}: {
  name: string
  iconUrl?: string | null
  size?: number
  /** The monogram's colours, in place of the theme's tint. */
  className?: string
}) {
  const [broken, setBroken] = useState(false)
  const src = safeImageUrl(iconUrl)
  const letters =
    name
      .split(/[\s_-]+/)
      .filter(Boolean)
      .slice(0, 2)
      .map((w) => w.charAt(0).toUpperCase())
      .join('') || '?'
  const style = { width: size, height: size }
  if (src && !broken) {
    return (
      <img
        src={src}
        alt=""
        referrerPolicy="no-referrer"
        onError={() => setBroken(true)}
        style={style}
        className="shrink-0 rounded-md border border-border object-cover"
      />
    )
  }
  return (
    <span
      aria-hidden
      style={style}
      className={cn(
        'inline-flex shrink-0 items-center justify-center rounded-md bg-primary/10 text-sm font-semibold text-primary-text',
        className,
      )}
    >
      {letters}
    </span>
  )
}

export function Section({
  title,
  subtitle,
  action,
  children,
  className,
}: {
  title: ReactNode
  subtitle?: ReactNode
  action?: ReactNode
  children: ReactNode
  className?: string
}) {
  const id = useId()
  return (
    <Panel title={title} subtitle={subtitle} labelledBy={id} actions={action} className={className}>
      {children}
    </Panel>
  )
}

const CLAMP = { 3: 'line-clamp-3', 4: 'line-clamp-4' } as const

/**
 * An agent's description, clamped to `lines` with Show more while it runs past them (NAS-1595). Measured, never
 * guessed from its length: the same text fits in three lines on a desktop and takes seven on a phone.
 */
export function Description({ text, lines }: { text: string; lines: keyof typeof CLAMP }) {
  const ref = useRef<HTMLParagraphElement>(null)
  const id = useId()
  const [open, setOpen] = useState(false)
  const [clamped, setClamped] = useState(false)
  useEffect(() => {
    const el = ref.current
    if (!el || open) return
    // 1 px of slack: a box that fits can still round a fraction of a line differently from its content.
    const check = () => setClamped(el.scrollHeight - el.clientHeight > 1)
    check()
    const ro = new ResizeObserver(check)
    ro.observe(el)
    return () => ro.disconnect()
  }, [open, text])
  return (
    <div className="space-y-1">
      <p ref={ref} id={id} className={cn('text-sm whitespace-pre-wrap', !open && CLAMP[lines])}>
        {/* Line breaks are kept, but a run of blank lines is one paragraph break: typed gaps read as holes. */}
        {text.trim().replace(/\n\s*\n\s*/g, '\n\n')}
      </p>
      {open || clamped ? (
        <Button
          variant="link"
          size="sm"
          aria-expanded={open}
          aria-controls={id}
          onClick={() => setOpen((o) => !o)}
          className="h-auto p-0 text-sm pointer-coarse:min-h-11"
        >
          {open ? copy.showLess : copy.showMore}
        </Button>
      ) : null}
    </div>
  )
}

/** In-app link to an agent's detail page, by UUID (AgentLink resolves names and falls back to text). */
export function AgentLinkTo({
  id,
  children,
  className,
  state,
}: {
  id: string
  children: ReactNode
  className?: string
  /** A list's `useSiblingState`, for Previous/Next on the agent page. */
  state?: () => HistoryState
}) {
  return (
    <Link
      to="/agents/$agentId"
      params={{ agentId: id }}
      search={{}}
      state={state}
      className={cn('underline-offset-4 hover:underline', className)}
    >
      {children}
    </Link>
  )
}

/**
 * Opens Chat with this agent (plan §9). Only running or parked A2A agents (the first message wakes a
 * parked one); harnesses never run as containers.
 */
export function TryItLink({
  id,
  name,
  display,
  harness,
  size = 'sm',
  variant = 'outline',
}: {
  id: string
  name: string
  display: DisplayStatus
  harness: boolean
  size?: 'sm' | 'xs'
  variant?: 'outline' | 'default'
}) {
  if (harness || (display !== 'running' && display !== 'parked')) return null
  return (
    <Link
      to="/chat"
      search={{ agent: id }}
      title={copy.tryItTitle(name)}
      {...asButton({ variant: variant, size: size, className: 'pointer-coarse:min-h-11' })}
    >
      <MessagesSquare aria-hidden /> {copy.tryIt}
    </Link>
  )
}

const SECTIONS = [
  { to: '/agents', label: copy.sections.all },
  { to: '/agents/mine', label: copy.sections.mine },
  { to: '/builds', label: copy.sections.builds },
] as const

/**
 * The Agents module's header, the same on All agents, Your agents and Builds: "Deploy an agent" in the top bar, the
 * module's title, a line about the open section, then the sections. A page whose empty state already offers Deploy
 * passes no `action`, so the button never shows twice.
 */
export function AgentsHeader({
  current,
  description,
  action,
}: {
  current: (typeof SECTIONS)[number]['to']
  description?: ReactNode
  action: ReactNode
}) {
  return (
    <>
      <TopBar actions={action} />
      <PageHeader title={copy.catalogTitle} description={description} />
      <AgentsNav current={current} />
    </>
  )
}

/** All agents · Your agents · Builds (the Builds page uses it too). */
export function AgentsNav({ current }: { current: (typeof SECTIONS)[number]['to'] }) {
  return <SectionNav label={copy.sections.label} sections={SECTIONS} current={current} />
}
