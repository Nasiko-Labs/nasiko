/**
 * The workspace's rail (`/code/$sessionId`): Code's heading and New session (back to the launcher), then the caller's
 * coding sessions as compact rows (a state dot, the title, harness · repository · time, and the ⋯ menu that
 * `SessionActions` is: Suspend while it runs, Rename, Delete; deleting the open one goes back to `/code`), the open
 * one marked, and Load more. The same list as `/code`'s (`useCodingSessions`), so both read one cache.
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
import { sessionStateLabel, type RuntimeState } from '@nasiko/features/chat/coding/session'
import { copy } from '../copy'
import { harnessLabel, lastActivity, shortRepo, storedState } from '../logic'
import type { CodeSessionSearch } from '../search'
import { SessionActions } from './SessionActions'

/** The state dot: running is the one that works; the others are quiet (the state is in words for screen readers). */
const DOT: Record<RuntimeState, string> = {
  running: 'bg-success',
  starting: 'bg-info',
  stopping: 'bg-muted-foreground/50',
  parked: 'bg-muted-foreground/50',
}

const ROW =
  'flex min-h-11 flex-col gap-0.5 rounded-md px-2 py-1.5 outline-none hover:bg-muted focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2 focus-visible:ring-offset-background'
const ROW_ACTIVE = 'bg-accent text-accent-foreground hover:bg-accent'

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
          'absolute top-1.5 right-1 size-8 opacity-0 group-focus-within/row:opacity-100 group-hover/row:opacity-100 data-[popup-open]:opacity-100 pointer-coarse:opacity-100',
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
  activeId,
  catalog,
  carry,
  onNavigate,
  ref: newSessionRef,
}: {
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
  const focusNewSession = () => {
    if (newSessionRef && typeof newSessionRef === 'object') newSessionRef.current?.focus()
  }
  return (
    <nav aria-label={copy.rail.label} className="flex h-full min-h-0 flex-col">
      <div className="flex h-12 shrink-0 items-center gap-2 pr-2 pl-4">
        <h2 className="min-w-0 flex-1 truncate text-sm font-medium">{copy.rail.heading}</h2>
        <Link
          ref={newSessionRef}
          to="/code"
          search={carry}
          onClick={onNavigate}
          {...asButton({
            variant: 'outline',
            size: 'sm',
            className: 'h-8 gap-1.5 pointer-coarse:min-h-11',
          })}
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
              <Skeleton key={i} className="h-11 motion-reduce:animate-none" />
            ))}
          </div>
        ) : list.isError && !rows.length ? (
          <p className="flex flex-wrap items-center gap-2 px-2 py-3 text-xs text-destructive">
            {copy.list.failed}
            <Button
              size="xs"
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
              const state = storedState(s)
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
                    className={cn(ROW, 'pr-9', active && ROW_ACTIVE)}
                  >
                    <span className="flex min-w-0 items-center gap-2">
                      <span
                        aria-hidden
                        className={cn(
                          'size-1.5 shrink-0 rounded-full',
                          state ? DOT[state] : 'bg-transparent',
                        )}
                      />
                      <span className={cn('truncate text-sm', active && 'font-medium')}>
                        {s.title || copy.untitled}
                      </span>
                    </span>
                    <span
                      className={cn(
                        'truncate pl-3.5 text-xs',
                        active ? 'text-accent-foreground' : 'text-muted-foreground',
                      )}
                    >
                      {facts.join(' · ')}
                    </span>
                    {state ? <span className="sr-only">, {sessionStateLabel(state)}</span> : null}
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
