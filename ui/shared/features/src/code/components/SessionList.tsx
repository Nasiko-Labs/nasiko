/**
 * "Your sessions" on `/code`: the caller's coding sessions (`GET /api/sessions`, newest activity first), each with its
 * title (the way into its workspace), harness, repository as `org/repo`, state, last activity and its ⋯ menu (Suspend
 * while it runs, Rename, Delete: `SessionActions`). Only the latest `LATEST` show, the launcher being the page's job; with
 * more, View all opens the newest session, whose rail lists every one (with its own Load more). Read again on window focus and after every turn
 * (`invalidateChat`). Titles are the owner's text, shown as text. Rows sit in one card, split by hairlines.
 */
import { Link } from '@tanstack/react-router'
import { RotateCw } from 'lucide-react'
import { useRef, useState } from 'react'
import { Badge } from '@nasiko/ui/primitives/badge'
import { Button, asButton } from '@nasiko/ui/primitives/button'
import { Card } from '@nasiko/ui/primitives/card'
import { StateCard } from '@nasiko/ui/composites/state-card'
import { useFrozenNow } from '@nasiko/app-core/useReturnTick'
import { relTime } from '@nasiko/features/agents/format'
import {
  codingSessionRows,
  useCodingSessions,
  type CodingSession,
  type Harness,
} from '@nasiko/features/chat/coding/api'
import { SESSION_STATE_BADGE, sessionStateLabel } from '@nasiko/features/chat/coding/session'
import { copy } from '../copy'
import { harnessLabel, lastActivity, runningCount, shortRepo, storedState } from '../logic'
import type { CodeSessionSearch } from '../search'
import { SessionActions } from './SessionActions'

/** Rows shown until View all (user, 2026-12-07). */
const LATEST = 5

export function SessionList({
  catalog,
  carry,
}: {
  /** The harness catalog, which names each session's harness ("OpenCode"). */
  catalog?: readonly Harness[]
  carry: CodeSessionSearch
}) {
  const list = useCodingSessions()
  const rows = codingSessionRows(list.data)
  const now = useFrozenNow(list.dataUpdatedAt).getTime()
  const more = !!list.hasNextPage
  const newest = rows[0]
  const hidden = rows.length > LATEST || more
  // A deleted row takes its menu with it: focus lands on the list's heading.
  const heading = useRef<HTMLHeadingElement>(null)
  // Nothing until there is a session to show: the launcher above is the whole page for a first visit.
  if (list.isPending || (!rows.length && !list.isError)) return null
  return (
    <section aria-labelledby="code-sessions" className="flex flex-col gap-3">
      <div className="flex flex-wrap items-baseline justify-between gap-3">
        <h2
          id="code-sessions"
          ref={heading}
          tabIndex={-1}
          className="text-sm font-semibold outline-none"
        >
          {copy.list.title}
        </h2>
        {rows.length ? (
          <span
            className="ml-auto text-xs text-muted-foreground tabular-nums"
            data-testid="session-count"
          >
            {copy.list.count(rows.length, more, runningCount(rows))}
          </span>
        ) : null}
        {hidden && newest ? (
          <Link
            to="/code/$sessionId"
            params={{ sessionId: newest.session_id }}
            search={{ ...carry, rail: true }}
            {...asButton({
              variant: 'link',
              className: 'h-auto p-0 text-xs pointer-coarse:min-h-11',
            })}
          >
            {copy.list.viewAll}
          </Link>
        ) : null}
      </div>
      {list.isError && !rows.length ? (
        <StateCard
          tone="error"
          title={copy.list.failed}
          action={
            <Button
              size="sm"
              variant="outline"
              className="pointer-coarse:min-h-11"
              onClick={() => void list.refetch()}
            >
              <RotateCw aria-hidden /> {copy.retry}
            </Button>
          }
        />
      ) : (
        <Card render={<ul />} className="gap-0 divide-y overflow-hidden py-0">
          {rows.slice(0, LATEST).map((s) => (
            <SessionRow
              key={s.session_id}
              session={s}
              catalog={catalog}
              carry={carry}
              now={now}
              onRemoved={() =>
                // The last one gone takes the list with it: focus goes to the launcher's box instead.
                (rows.length > 1
                  ? heading.current
                  : document.getElementById('chat-composer')
                )?.focus()
              }
            />
          ))}
        </Card>
      )}
      {list.isError && rows.length ? (
        <p className="text-xs text-destructive">
          {copy.list.failed}{' '}
          <Button
            variant="link"
            className="h-auto p-0 align-baseline text-xs text-destructive pointer-coarse:min-h-11"
            onClick={() => void list.refetch()}
          >
            {copy.retry}
          </Button>
        </p>
      ) : null}
    </section>
  )
}

function SessionRow({
  session: s,
  catalog,
  carry,
  now,
  onRemoved,
}: {
  session: CodingSession
  catalog?: readonly Harness[]
  carry: CodeSessionSearch
  now: number
  onRemoved(): void
}) {
  const state = storedState(s)
  const repo = shortRepo(s.workspace_repo)
  const harness = harnessLabel(s, catalog)
  const at = lastActivity(s)
  const title = s.title || copy.untitled
  /** What the row's last action came to, when it has something to say (a refusal). */
  const [note, setNote] = useState<string | null>(null)
  return (
    <li
      className="flex flex-wrap items-center gap-x-3 gap-y-1 px-4 py-2.5"
      data-testid="code-session"
    >
      <div className="flex min-w-0 flex-1 flex-col gap-0.5">
        <Link
          to="/code/$sessionId"
          params={{ sessionId: s.session_id }}
          search={carry}
          title={s.title ?? undefined}
          className="truncate rounded-sm text-sm font-medium underline-offset-4 outline-none hover:underline focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2 focus-visible:ring-offset-background pointer-coarse:min-h-11 pointer-coarse:leading-11"
        >
          {title}
        </Link>
        <span className="flex min-w-0 items-center gap-1.5 text-xs text-muted-foreground">
          {harness ? (
            <span className="shrink-0">
              <span className="sr-only">{copy.list.harness} </span>
              {harness}
            </span>
          ) : null}
          {harness ? <span aria-hidden>·</span> : null}
          <span className="min-w-0 truncate font-mono" title={s.workspace_repo ?? undefined}>
            <span className="sr-only">{copy.list.repo} </span>
            {repo ?? copy.list.noRepo}
          </span>
        </span>
      </div>
      {state ? (
        <Badge variant={SESSION_STATE_BADGE[state]} data-testid="session-state">
          <span className="sr-only">{copy.list.state} </span>
          {sessionStateLabel(state)}
        </Badge>
      ) : null}
      {at ? (
        <span className="w-20 shrink-0 text-right text-xs text-muted-foreground tabular-nums">
          <span className="sr-only">{copy.list.lastActive} </span>
          {relTime(at, Math.max(now, Date.parse(at) || now))}
        </span>
      ) : null}
      <SessionActions
        session={s}
        title={title}
        carry={carry}
        onNote={setNote}
        onRemoved={onRemoved}
      />
      {note ? (
        <p className="basis-full text-xs text-muted-foreground" data-testid="session-action-note">
          {note}
        </p>
      ) : null}
    </li>
  )
}
