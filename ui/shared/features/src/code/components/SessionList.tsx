/**
 * "Your sessions" on `/code`: the caller's coding sessions (`GET /api/sessions`, newest activity first), each with its
 * title (the way into its workspace), harness, repository as `org/repo`, state, last activity and its ⋯ menu (Suspend
 * while it runs, Rename, Delete: `SessionActions`), then Load more. Read again on window focus and after every turn
 * (`invalidateChat`). Titles are the owner's text, shown as text. Drawn with the Nasiko UI Design System
 * (`@nasiko/ui/nasiko`); a failed first read is the app's own error card.
 */
import { Link } from '@tanstack/react-router'
import { RotateCw } from 'lucide-react'
import { useRef, useState } from 'react'
import { NdsButton } from '@nasiko/ui/nasiko/button'
import { NdsCard } from '@nasiko/ui/nasiko/card'
import { NdsChip } from '@nasiko/ui/nasiko/chip'
import { NDS_FOCUS } from '@nasiko/ui/nasiko/focus'
import { Button } from '@nasiko/ui/primitives/button'
import { Skeleton } from '@nasiko/ui/primitives/skeleton'
import { StateCard } from '@nasiko/ui/composites/state-card'
import { cn } from '@nasiko/ui/lib/utils'
import { useFrozenNow } from '@nasiko/app-core/useReturnTick'
import { relTime } from '@nasiko/features/agents/format'
import {
  codingSessionRows,
  useCodingSessions,
  type CodingSession,
  type Harness,
} from '@nasiko/features/chat/coding/api'
import { SESSION_STATE_CHIP, sessionStateLabel } from '@nasiko/features/chat/coding/session'
import { copy } from '../copy'
import { harnessLabel, lastActivity, runningCount, shortRepo, storedState } from '../logic'
import type { CodeSessionSearch } from '../search'
import { SessionActions } from './SessionActions'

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
  // A deleted row takes its menu with it: focus lands on the list's heading.
  const heading = useRef<HTMLHeadingElement>(null)
  return (
    <section aria-labelledby="code-sessions" className="flex flex-col gap-3 font-nds-body">
      <div className="flex flex-wrap items-baseline justify-between gap-3">
        <h2
          id="code-sessions"
          ref={heading}
          tabIndex={-1}
          className="text-nds-body-primary font-bold text-nds-primary outline-none"
        >
          {copy.list.title}
        </h2>
        {rows.length ? (
          <span
            className="text-nds-body-tertiary text-nds-secondary tabular-nums"
            data-testid="session-count"
          >
            {copy.list.count(rows.length, more, runningCount(rows))}
          </span>
        ) : null}
      </div>
      {list.isPending ? (
        <div className="space-y-1" aria-busy>
          <span className="sr-only">{copy.list.loading}</span>
          {[0, 1, 2].map((i) => (
            <Skeleton key={i} className="h-14 rounded-nds-8 motion-reduce:animate-none" />
          ))}
        </div>
      ) : list.isError && !rows.length ? (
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
      ) : !rows.length ? (
        <NdsCard
          render={<p />}
          className="border-dashed px-4 py-6 text-center text-nds-body-secondary text-nds-secondary"
          data-testid="sessions-empty"
        >
          {copy.list.empty}
        </NdsCard>
      ) : (
        <NdsCard render={<ul />} className="divide-y divide-nds-primary overflow-hidden">
          {rows.map((s) => (
            <SessionRow
              key={s.session_id}
              session={s}
              catalog={catalog}
              carry={carry}
              now={now}
              onRemoved={() => heading.current?.focus()}
            />
          ))}
        </NdsCard>
      )}
      {more ? (
        <NdsButton
          size="sm"
          variant="tertiary"
          className="self-center pointer-coarse:min-h-11"
          disabled={list.isFetchingNextPage}
          onClick={() => void list.fetchNextPage()}
        >
          {list.isFetchingNextPage ? copy.list.loadingMore : copy.list.loadMore}
        </NdsButton>
      ) : null}
      {list.isError && rows.length ? (
        <p className="text-nds-body-tertiary text-nds-error">
          {copy.list.failed}{' '}
          <NdsButton
            variant="link"
            className="h-auto p-0 align-baseline text-nds-body-tertiary text-nds-error pointer-coarse:min-h-11"
            onClick={() => void list.refetch()}
          >
            {copy.retry}
          </NdsButton>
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
      className="flex flex-wrap items-center gap-x-4 gap-y-1 px-4 py-3"
      data-testid="code-session"
    >
      <Link
        to="/code/$sessionId"
        params={{ sessionId: s.session_id }}
        search={carry}
        title={s.title ?? undefined}
        className={cn(
          'min-w-0 flex-[1_1_16rem] truncate rounded-nds-4 text-nds-body-secondary font-medium text-nds-primary underline-offset-2 hover:underline pointer-coarse:min-h-11 pointer-coarse:leading-11',
          NDS_FOCUS,
        )}
      >
        {title}
      </Link>
      {harness ? (
        <span className="w-28 shrink-0 truncate text-nds-body-tertiary text-nds-secondary">
          <span className="sr-only">{copy.list.harness} </span>
          {harness}
        </span>
      ) : null}
      <span
        className="w-44 max-w-full shrink-0 truncate font-nds-mono text-nds-body-tertiary text-nds-secondary"
        title={s.workspace_repo ?? undefined}
      >
        <span className="sr-only">{copy.list.repo} </span>
        {repo ?? copy.list.noRepo}
      </span>
      <span className="w-28 shrink-0">
        {state ? (
          <NdsChip variant={SESSION_STATE_CHIP[state]} size="sm" data-testid="session-state">
            <span className="sr-only">{copy.list.state} </span>
            {sessionStateLabel(state)}
          </NdsChip>
        ) : null}
      </span>
      {at ? (
        <span className="w-24 shrink-0 text-right text-nds-body-tertiary text-nds-secondary tabular-nums">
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
        <p
          className="basis-full text-nds-body-tertiary text-nds-secondary"
          data-testid="session-action-note"
        >
          {note}
        </p>
      ) : null}
    </li>
  )
}
