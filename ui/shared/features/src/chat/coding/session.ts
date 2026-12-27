/**
 * A coding session as its chat and Code show it (oss/docs/HARNESS_SESSIONS.md §2, §4), pure: the sandbox's state for the
 * header's chip, Code's list and rail and the sleeping line, and the repository as a link.
 */
import type { VariantProps } from 'class-variance-authority'
import type { badgeVariants } from '@nasiko/ui/primitives/badge'
import { copy, errorCopy } from '../copy'
import { isLivePhase, type LiveTurn } from '../turnMachine'
import { RUNTIME_STATES, type RuntimeState } from './types'

export type { RuntimeState }

const limit = errorCopy.codingSessionLimit
/** A start refused because every running session is busy (`last_start_error` `session_limit`): the chat's own words. */
export const sessionLimitWords = `${limit.problem} ${limit.cause} ${limit.action}`

/** A state in words ("Sleeping"). */
export const sessionStateLabel = (state: RuntimeState) => copy.sessionState[state]

/**
 * Each state's `Badge` variant (the chat header and Code's list): running is the one that works, starting is on its way,
 * going to sleep is a warning that it is stopping, sleeping is quiet. Each says so in words too, never by colour alone.
 */
export const SESSION_STATE_BADGE: Record<
  RuntimeState,
  NonNullable<VariantProps<typeof badgeVariants>['variant']>
> = {
  starting: 'info',
  running: 'success',
  stopping: 'warning',
  parked: 'muted',
}

const isRuntimeState = (s: string | null | undefined): s is RuntimeState =>
  (RUNTIME_STATES as readonly (string | null | undefined)[]).includes(s)

/**
 * The state to show. `stored` is the session's (`GET /api/sessions/{id}`, else its chat row's), read at `storedAt`.
 * This tab's own turn knows better while it runs: its `sandbox` frame means starting, a later frame running. A state
 * read before that turn started says nothing about the session now, so none shows until it is read again (the page
 * reads it again when the turn ends). A state this client doesn't know shows nothing.
 */
export function sessionState(
  stored: string | null | undefined,
  storedAt: number,
  live: Pick<LiveTurn, 'coding' | 'phase' | 'startedAt' | 'state'> | undefined,
): RuntimeState | null {
  if (live?.coding) {
    if (isLivePhase(live.phase) && live.state.sandbox === 'starting') return 'starting'
    if (live.phase === 'streaming') return 'running'
    if (storedAt < live.startedAt) return null
  }
  return isRuntimeState(stored) ? stored : null
}

/**
 * A session's repository (`workspace_repo`, an https or ssh URL, `routes.rs` `valid_repo`) as a link: `org/repo`,
 * browsed at `https://<host>/<org>/<repo>`. An https URL keeps its port; an ssh URL is browsed on the same host over
 * https, its user and ssh port dropped. `.git` goes either way. Anything else is plain text.
 */
export function repoLink(repo: string): { label: string; href: string | null } {
  let url: URL
  try {
    url = new URL(repo)
  } catch {
    return { label: repo, href: null }
  }
  const path = url.pathname
    .replace(/^\/+|\/+$/g, '')
    .replace(/\.git$/, '')
    .replace(/\/+$/, '')
  if (!path || (url.protocol !== 'https:' && url.protocol !== 'ssh:'))
    return { label: repo, href: null }
  const host = url.protocol === 'https:' ? url.host : url.hostname
  return { label: path, href: `https://${host}/${path}` }
}
