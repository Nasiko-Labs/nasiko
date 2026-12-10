/**
 * The workspace's rail (`/code/$sessionId`): Code's heading and New session (back to the launcher), then the caller's
 * coding sessions as compact rows (a state dot, the title, harness · repository · time, and the ⋯ menu that
 * `SessionActions` is: Suspend while it runs, Rename, Delete; deleting the open one goes back to `/code`), the open
 * one marked, and Load more. The dot is the session's one status (`logic.ts` `sessionStatus`, as the list's badge),
 * an unread one's title stands out; the open session has nothing unread. The same list as `/code`'s (`useCodingSessions`), so both read one cache. Rows are Chat's
 * rail rows (`RAIL_ROW`, the open one `RAIL_ROW_ACTIVE`) and the header is Chat's rail header.
 */
import { Link } from '@tanstack/react-router'
import { Plus, RotateCw } from 'lucide-react'
import { useState, type ReactNode, type Ref } from 'react'
import { Button, asButton } from '@nasiko/ui/primitives/button'
import { Skeleton } from '@nasiko/ui/primitives/skeleton'
import { cn } from '@nasiko/ui/lib/utils'
import { useFrozenNow } from '@nasiko/app-core/useReturnTick'
import { relTime } from '@nasiko/features/agents/format'
import {
  codingSessionRows,
  useCodingSessions,
  type CodingSession,
  type Harness,
} from '@nasiko/features/chat/coding/api'
import { useCodingSignals } from '@nasiko/features/chat/coding/signals'
import { RAIL_ROW, RAIL_ROW_ACTIVE } from '@nasiko/features/chat/components/turnStyles'
import { copy } from '../copy'
import {
  harnessLabel,
  isUnread,
  lastActivity,
  sessionStatus,
  shortRepo,
  statusLabel,
} from '../logic'
import type { CodeSessionSearch } from '../search'
import { useSeen } from '../seen'
import { SessionActions } from './SessionActions'
import { StatusDot } from './SessionStatus'

/**
 * A rail row: its link (`children`), its ⋯ menu over the link's right end (shown on hover or focus, on the open row,
 * and always on touch screens), and what its last action came to. A deleted row's focus goes to New session.
 */
function RailRow({
  session,
  active,
  carry,
  onRemoved,
  children,
}: {
  session: CodingSession
  active: boolean
  carry: CodeSessionSearch
  onRemoved(): void
  children: ReactNode
}) {
  const [note, setNote] = useState<string | null>(null)
  return (
    <li className="group/row relative">
      {children}
      <SessionActions
        session={session}
        title={session.title || copy.untitled}
        open={active}
        carry={carry}
        onNote={setNote}
        onRemoved={onRemoved}
        className={cn(
          'absolute top-1/2 right-1.5 -translate-y-1/2 opacity-0 group-focus-within/row:opacity-100 group-hover/row:opacity-100 data-[popup-open]:opacity-100 pointer-coarse:opacity-100',
          active && 'opacity-100',
        )}
      />
      {note ? (
        <p
          className="px-2 pt-0.5 pb-1 text-xs text-muted-foreground"
          data-testid="session-action-note"
        >
          {note}
        </p>
      ) : null}
    </li>
  )
}

export function SessionRail({
  userId,
  activeId,
  catalog,
  carry,
  onNavigate,
  ref: newSessionRef,
}: {
  /** The viewer: whose approvals, turns and seen sessions the statuses read. */
  userId: string
  activeId: string
  catalog?: readonly Harness[]
  carry: CodeSessionSearch
  /** A row or New session was followed (the phone sheet closes). */
  onNavigate?(): void
  ref?: Ref<HTMLAnchorElement>
}) {
  const list = useCodingSessions()
  const rows = codingSessionRows(list.data)
  const now = useFrozenNow(list.dataUpdatedAt).getTime()
  const signals = useCodingSignals(
    userId,
    rows.map((s) => s.session_id),
  )
  const seen = useSeen(userId)
  const focusNewSession = () => {
    if (newSessionRef && typeof newSessionRef === 'object') newSessionRef.current?.focus()
  }
  return (
    <nav aria-label={copy.rail.label} className="flex h-full min-h-0 flex-col">
      <div className="flex h-12 shrink-0 items-center gap-1 pr-2 pl-4">
        <h2 className="min-w-0 flex-1 truncate text-sm font-medium">{copy.rail.heading}</h2>
        <Link
          ref={newSessionRef}
          to="/code"
          search={carry}
          onClick={onNavigate}
          {...asButton({ variant: 'ghost', size: 'sm', className: 'pointer-coarse:min-h-11' })}
        >
          <Plus aria-hidden />
          {copy.rail.newSession}
        </Link>
      </div>
      <div className="min-h-0 flex-1 overflow-y-auto px-2 pb-3">
        {list.isPending ? (
          <div className="space-y-1" aria-busy>
            <span className="sr-only">{copy.list.loading}</span>
            {[0, 1, 2, 3].map((i) => (
              <Skeleton key={i} className="h-11 rounded-md motion-reduce:animate-none" />
            ))}
          </div>
        ) : list.isError && !rows.length ? (
          <p className="flex flex-wrap items-center gap-2 px-2 py-3 text-xs text-destructive">
            {copy.list.failed}
            <Button
              size="sm"
              variant="outline"
              className="pointer-coarse:min-h-11"
              onClick={() => void list.refetch()}
            >
              <RotateCw aria-hidden /> {copy.retry}
            </Button>
          </p>
        ) : (
          <ul className="space-y-0.5">
            {rows.map((s) => {
              const active = s.session_id === activeId
              const status = sessionStatus(s, {
                approvals: signals.approvals.get(s.session_id) ?? 0,
                live: signals.live.has(s.session_id),
                open: active,
                seen,
              })
              const repo = shortRepo(s.workspace_repo)
              const at = lastActivity(s)
              const facts = [
                harnessLabel(s, catalog),
                repo,
                at ? relTime(at, Math.max(now, Date.parse(at) || now)) : null,
              ].filter(Boolean)
              return (
                <RailRow
                  key={s.session_id}
                  session={s}
                  active={active}
                  carry={carry}
                  onRemoved={focusNewSession}
                >
                  <Link
                    to="/code/$sessionId"
                    params={{ sessionId: s.session_id }}
                    search={carry}
                    // A click lets go of the row, so the opened session focuses its composer; Enter keeps the rail.
                    onClick={(e) => {
                      if (e.detail > 0) e.currentTarget.blur()
                      onNavigate?.()
                    }}
                    aria-current={active ? 'page' : undefined}
                    title={s.title ?? undefined}
                    data-testid="code-rail-row"
                    className={cn(RAIL_ROW, 'pr-10', active && RAIL_ROW_ACTIVE)}
                  >
                    <StatusDot status={status} />
                    <span className="min-w-0 flex-1">
                      <span
                        className={cn(
                          'block truncate text-sm',
                          active && 'font-medium',
                          isUnread(status) && 'font-semibold',
                        )}
                      >
                        {s.title || copy.untitled}
                      </span>
                      <span
                        className={cn(
                          'block truncate text-xs',
                          active ? 'text-accent-foreground' : 'text-muted-foreground',
                        )}
                      >
                        {facts.join(' · ')}
                      </span>
                    </span>
                    {status ? <span className="sr-only">, {statusLabel(status)}</span> : null}
                  </Link>
                </RailRow>
              )
            })}
          </ul>
        )}
        {list.hasNextPage ? (
          <Button
            size="sm"
            variant="ghost"
            className="mt-2 w-full pointer-coarse:min-h-11"
            disabled={list.isFetchingNextPage}
            onClick={() => void list.fetchNextPage()}
          >
            {list.isFetchingNextPage ? copy.list.loadingMore : copy.list.loadMore}
          </Button>
        ) : null}
      </div>
    </nav>
  )
}
