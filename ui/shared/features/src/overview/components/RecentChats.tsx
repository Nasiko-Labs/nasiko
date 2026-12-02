/**
 * Recent chats: the viewer's newest chats (the chat rail's own list and cache, so Chat opens warm), each with who it
 * talks to, named by chat's `chatIdentity` exactly as the rail names it. Recorded harness chats stay in Chat's Recorded
 * view; a coding session is listed too and opens in Code, its home. The dot is the agent's status in the directory (the
 * Orchestrator's is its own colour); the name beside it says who.
 */
import { Link } from '@tanstack/react-router'
import { useRef } from 'react'
import { MessageSquare } from 'lucide-react'
import { asButton } from '@nasiko/ui/primitives/button'
import { relTime } from '@nasiko/features/agents/format'
import { displayStatus } from '@nasiko/features/agents/status'
import type { Agent } from '@nasiko/features/agents/types'
import { sessionRows, useChatSessions } from '@nasiko/features/chat/api'
import { useHarnesses } from '@nasiko/features/chat/coding/api'
import { chatIdentity } from '@nasiko/features/chat/identity'
import { cn } from '@nasiko/ui/lib/utils'
import { copy } from '../copy'
import { RECENT_SESSION_ROWS } from '../tuning'
import { Card, CardError, CardQuiet, CardSkeleton, TOUCH } from './Card'

const DOT = {
  running: 'bg-success',
  deploying: 'bg-info',
  attention: 'bg-destructive',
} as Partial<Record<string, string>>

export function RecentChats({
  byId,
  username,
  now,
  className,
  hideEmpty = false,
}: {
  byId: ReadonlyMap<string, Agent>
  username: string
  now: number
  className?: string
  /** The Overview's rule (user 2026-11-06): with nothing to show, render nothing instead of the quiet state. */
  hideEmpty?: boolean
}) {
  const titleRef = useRef<HTMLHeadingElement>(null)
  const chats = useChatSessions()
  const all = sessionRows(chats.data)
  // The harness catalog names a coding session as Chat does ("OpenCode"), read only when one is listed.
  const harnesses = useHarnesses(all.some((r) => !!r.harness))
  const rows = all
    .map((r) => ({ row: r, who: chatIdentity(r, byId, username, harnesses.data) }))
    .filter((c) => c.who.kind !== 'recorded')
    .slice(0, RECENT_SESSION_ROWS)
  if (hideEmpty && !chats.isPending && !chats.isError && !rows.length) return null
  return (
    <Card
      id="overview-chats"
      title={copy.chats.title}
      to="/chat"
      linkLabel={copy.chats.link}
      titleRef={titleRef}
      className={className}
    >
      {chats.isPending ? (
        <CardSkeleton rows={5} />
      ) : chats.isError ? (
        <CardError
          what={copy.chats.what}
          onRetry={() => void chats.refetch()}
          titleRef={titleRef}
        />
      ) : !rows.length ? (
        <CardQuiet
          Icon={MessageSquare}
          title={copy.chats.none}
          detail={copy.cardQuiet.chatsDetail}
          action={
            <Link to="/chat" {...asButton({ variant: 'outline', size: 'sm', className: TOUCH })}>
              {copy.quiet.startChat}
            </Link>
          }
          testId="chats-quiet"
        />
      ) : (
        <ul className="divide-y divide-border">
          {rows.map(({ row, who }) => (
            <li
              key={row.session_id}
              data-testid="recent-chat"
              className="flex min-h-11 items-center gap-4 py-2 text-sm"
            >
              <span
                aria-hidden
                className={cn(
                  'size-2 shrink-0 rounded-full',
                  who.kind === 'orchestrator'
                    ? 'bg-primary'
                    : (DOT[displayStatus(who.status, false)] ?? 'bg-muted-foreground/40'),
                )}
              />
              <Link
                to={who.kind === 'coding' ? '/code/$sessionId' : '/chat/$sessionId'}
                params={{ sessionId: row.session_id }}
                className="min-w-0 flex-1 truncate font-medium underline-offset-4 hover:underline"
              >
                {row.title || copy.needs.untitledChat}
              </Link>
              <span className="hidden max-w-[40%] shrink-0 truncate text-xs text-muted-foreground @[360px]/card:inline">
                {who.name}
              </span>
              <span className="w-28 shrink-0 text-right text-xs whitespace-nowrap text-muted-foreground tabular-nums">
                {relTime(row.updated_at ?? row.created_at, now)}
              </span>
            </li>
          ))}
        </ul>
      )}
    </Card>
  )
}
