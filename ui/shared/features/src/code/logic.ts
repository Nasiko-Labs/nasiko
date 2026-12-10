/**
 * Code's pure rules: which harness the launcher picks, whose modes it offers, and how a session reads in the list and
 * the rail.
 */
import { isSessionAgent } from '@nasiko/features/agents/status'
import type { Agent } from '@nasiko/features/agents/types'
import type { CodingSession, Harness } from '@nasiko/features/chat/coding/api'
import {
  repoLink,
  sessionState,
  sessionStateLabel,
  type RuntimeState,
} from '@nasiko/features/chat/coding/session'
import { harnessName } from '@nasiko/features/chat/identity'
import { copy } from './copy'
import type { Seen } from './seen'

/**
 * The launcher's harness: `asked` (`?harness=`) when the catalog lists it, else the one this person picked last, else
 * the catalog's first. Null while the catalog lists none (sessions off or not set up).
 */
export function pickHarness(
  catalog: readonly Harness[],
  asked: string | undefined,
  remembered: string | null,
): Harness | null {
  return (
    catalog.find((h) => h.id === asked) ??
    catalog.find((h) => h.id === remembered) ??
    catalog[0] ??
    null
  )
}

/** A URL-like run in a task, up to whitespace or a quote or bracket that would close it. */
const URL_LIKE = /\b(?:(?:https?|ssh):\/\/|git@)[^\s<>"'`()[\]{}]+/gi
/** Sentence punctuation a pasted link picks up at its end. */
const TRAILING = /[.,;:!?]+$/

/**
 * The repository a task names, for the session to clone (`POST /api/sessions` `repo`): the first link in it that reads
 * as one, as the person pasted it. A repository link is `ssh://…`, `git@host:org/repo`, one ending in `.git`, or an
 * `http(s)` link to exactly `host/org/repo`, so a link to an issue, a file or a docs page is not one. Its own words
 * (the scheme, credentials, length) are checked afterwards by `repoWords`, as the server checks them. Null when the
 * task names none.
 */
export function repoInTask(task: string): string | null {
  for (const [raw] of task.matchAll(URL_LIKE)) {
    const link = raw.replace(TRAILING, '')
    if (/^ssh:\/\//i.test(link) || /^git@[^:]+:.+/i.test(link) || /\.git\/?$/i.test(link))
      return link
    const path = /^https?:\/\/[^/]+(\/[^?#]*)?$/i.exec(link)?.[1] ?? ''
    if (path.split('/').filter(Boolean).length === 2) return link
  }
  return null
}

/** A session's repository as `org/repo`, or null for none. */
export const shortRepo = (repo: string | null | undefined): string | null =>
  repo ? repoLink(repo).label : null

/**
 * When a session last did something: its last turn, else when it was opened (`created_at`; an older server sends none,
 * and then a session with no turn has no time).
 */
export const lastActivity = (s: Pick<CodingSession, 'last_turn_at' | 'created_at'>) =>
  s.last_turn_at ?? s.created_at ?? null

/** A session's state as stored (the list's read), or null for one this client doesn't know. */
export const storedState = (s: Pick<CodingSession, 'runtime_state'>): RuntimeState | null =>
  sessionState(s.runtime_state, 0, undefined)

/** A session's harness as people read it: the catalog's name, else the id made readable. */
export const harnessLabel = (s: Pick<CodingSession, 'harness'>, catalog?: readonly Harness[]) =>
  s.harness ? harnessName(s.harness, catalog) : null

/**
 * A session's one status in the list and the rail, first match wins: Needs approval (an approval of its waits), Working
 * (a turn runs: the server's `running_turn_id`, or this tab's own turn), Failed (its last turn failed and the person
 * hasn't opened it since), Finished (a turn ended since they last opened it: unread), then its sandbox's state as
 * stored (Sleeping, Running…). Null when none applies (a state this client doesn't know).
 */
export type SessionStatus =
  { kind: 'approval' | 'working' | 'failed' | 'finished' } | { kind: 'state'; state: RuntimeState }

export function sessionStatus(
  s: Pick<
    CodingSession,
    'session_id' | 'running_turn_id' | 'last_turn_at' | 'last_turn_state' | 'runtime_state'
  >,
  at: {
    /** Its pending approvals. */
    approvals: number
    /** This tab runs a turn on it. */
    live: boolean
    /** It is open now (the workspace's own): nothing in it is unseen. */
    open: boolean
    /** What the person has seen of their sessions (`seen.ts`). */
    seen: Seen
  },
): SessionStatus | null {
  if (at.approvals > 0) return { kind: 'approval' }
  if (s.running_turn_id || at.live) return { kind: 'working' }
  const seenAt = Object.hasOwn(at.seen.seen, s.session_id) ? at.seen.seen[s.session_id] : undefined
  if (!at.open && turnUnseen(s.last_turn_at, seenAt, at.seen.since))
    return { kind: s.last_turn_state === 'failed' ? 'failed' : 'finished' }
  const state = storedState(s)
  return state ? { kind: 'state', state } : null
}

/** A status in words ("Needs approval", "Sleeping"). */
export const statusLabel = (status: SessionStatus) =>
  status.kind === 'state' ? sessionStateLabel(status.state) : copy.status[status.kind]

/** A status worth opening the session for: Finished and Failed are unread, and their titles stand out. */
export const isUnread = (status: SessionStatus | null) =>
  status?.kind === 'finished' || status?.kind === 'failed'

/**
 * Whether a turn ended after the person last looked: its `last_turn_at` is newer than the one they saw (compared as
 * instants; the server stamps both), or, with no record of the session, newer than when records began.
 */
export function turnUnseen(
  lastTurnAt: string | null | undefined,
  seenAt: string | undefined,
  since: number,
): boolean {
  const ended = lastTurnAt ? Date.parse(lastTurnAt) : NaN
  if (Number.isNaN(ended)) return false
  if (seenAt === undefined) return ended > since
  const seen = Date.parse(seenAt)
  return Number.isNaN(seen) || ended > seen
}

/** Running sessions among `sessions` (the count line). */
export const runningCount = (sessions: readonly CodingSession[]) =>
  sessions.filter((s) => storedState(s) === 'running').length

/**
 * The caller's own harness agent for `harnessId`, from what the page already holds: the agents directory (an agent of
 * `workload_kind: harness` for that harness; no listing shows anyone else's) or, before it has one, a listed session of
 * that harness. Null when neither knows one: the first session of that harness creates it.
 */
export function ownHarnessAgent(
  harnessId: string,
  directory: readonly Agent[] | undefined,
  sessions: readonly Pick<CodingSession, 'harness' | 'agent_id'>[],
): string | null {
  const listed = directory?.find((a) => isSessionAgent(a) && a.harness_id === harnessId)
  if (listed) return listed.id
  return sessions.find((s) => s.harness === harnessId && s.agent_id)?.agent_id ?? null
}
