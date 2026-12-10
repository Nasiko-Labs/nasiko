/**
 * A session's one status (`logic.ts` `sessionStatus`), drawn in status tokens and always in words too: a `Badge` in the
 * list, a dot in the rail (whose row says the words to screen readers). Its sandbox's state keeps the look it had
 * (`SESSION_STATE_BADGE`); Needs approval warns, Working is on its way, Failed is the destructive colour, and Finished
 * carries an unread dot. Each shows what it means on hover.
 */
import { CircleAlert, LoaderCircle } from 'lucide-react'
import { Badge } from '@nasiko/ui/primitives/badge'
import { cn } from '@nasiko/ui/lib/utils'
import { SESSION_STATE_BADGE, type RuntimeState } from '@nasiko/features/chat/coding/session'
import { copy } from '../copy'
import { statusLabel, type SessionStatus } from '../logic'

type Kind = Exclude<SessionStatus['kind'], 'state'>

const BADGE = {
  approval: { variant: 'warning', className: '' },
  working: { variant: 'info', className: '' },
  failed: { variant: 'outline', className: 'border-destructive/40 text-destructive' },
  finished: { variant: 'success', className: '' },
} as const satisfies Record<Kind, { variant: string; className: string }>

/** The rail's dot, in the same colours as the badges. */
const DOT: Record<Kind | RuntimeState, string> = {
  approval: 'text-warning',
  working: 'text-info motion-safe:animate-pulse',
  failed: 'text-destructive',
  finished: 'text-success',
  running: 'text-success',
  starting: 'text-info',
  stopping: 'text-warning',
  parked: 'text-muted-foreground',
}

/** The list row's badge. Its sandbox's state is `session-state`, as before; the others are `session-status`. */
export function StatusBadge({ status }: { status: SessionStatus | null }) {
  if (!status) return null
  if (status.kind === 'state')
    return (
      <Badge variant={SESSION_STATE_BADGE[status.state]} data-testid="session-state">
        <span className="sr-only">{copy.list.state} </span>
        {statusLabel(status)}
      </Badge>
    )
  const look = BADGE[status.kind]
  return (
    <Badge
      variant={look.variant}
      className={look.className}
      title={copy.statusHint[status.kind]}
      data-testid="session-status"
      data-status={status.kind}
    >
      <span className="sr-only">{copy.list.state} </span>
      {status.kind === 'working' ? (
        <LoaderCircle aria-hidden className="animate-spin motion-reduce:animate-none" />
      ) : status.kind === 'failed' ? (
        <CircleAlert aria-hidden />
      ) : status.kind === 'finished' ? (
        <span aria-hidden className="size-1.5 rounded-full bg-current" />
      ) : null}
      {statusLabel(status)}
    </Badge>
  )
}

/** The rail row's dot; the row says the status in words (`statusLabel`). */
export function StatusDot({ status }: { status: SessionStatus | null }) {
  const tone = status ? DOT[status.kind === 'state' ? status.state : status.kind] : null
  return (
    <span
      aria-hidden
      title={status && status.kind !== 'state' ? copy.statusHint[status.kind] : undefined}
      data-status={status ? (status.kind === 'state' ? status.state : status.kind) : undefined}
      className={cn('size-2 shrink-0 rounded-full bg-current', tone ?? 'text-transparent')}
    />
  )
}
