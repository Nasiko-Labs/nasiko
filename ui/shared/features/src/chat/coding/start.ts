/**
 * Starting a coding session (oss/docs/HARNESS_SESSIONS.md §1, §4): open it (`POST /api/sessions`, which creates its
 * chat and, on a user's first session of a harness, their harness agent), then send the first message into it as a
 * coding turn: the client saves the user row, the server the reply. One try never opens a second session. Code's
 * launcher (`features/code`) is the one place that starts sessions.
 */
import { useQueryClient, type QueryClient } from '@tanstack/react-query'
import { useRef, useState } from 'react'
import { agentKeys } from '@nasiko/features/agents/api'
import {
  chatKeys,
  ensureChatSessions,
  readChatSessionsNow,
  sessionRows,
  upsertSessionRow,
} from '../api'
import { announce } from '../announce'
import { copy } from '../copy'
import { writeDraft } from '../drafts'
import {
  openSessionFailure,
  repoProblemText,
  sendErrorText,
  type OpenSessionFailure,
} from '../errors'
import { chatKind } from '../format'
import { targetIdentity, type HarnessName } from '../identity'
import { useChatRegistry } from '../registry'
import { tooLongToSend } from '../send'
import { CODING_SESSION_TITLE, CODING_TRANSCRIPT } from '../serverContract'
import { tuning } from '../tuning'
import { codingSessionKeys, useOpenCodingSession } from './api'
import { repoProblem } from './repo'

export type { OpenSessionFailure }

/** What's wrong with a repository as typed, in words, with the ssh URL one click puts in place of a scp-like one. */
export interface RepoWords {
  text: string
  /** The repository as an ssh URL (for `git@host:org/repo`), else null. */
  fix: string | null
  /** The fix's button ("Use ssh://…"), else null. */
  fixLabel: string | null
}

/** `coding/repo.ts` `repoProblem` in words; null when the repository is usable or blank (none). */
export function repoWords(value: string): RepoWords | null {
  const problem = repoProblem(value)
  if (!problem) return null
  const fix = problem.kind === 'scpLike' ? problem.fix : null
  return { text: repoProblemText(problem), fix, fixLabel: fix ? copy.repo.useFix(fix) : null }
}

export interface StartInput {
  harness: HarnessName
  /** The first message (trimmed by the caller); a session opened for a message never sent would be left empty. */
  text: string
  /** The repository to clone into `/workspace`; blank for none. */
  repo: string
  /** The session's mode as `agent:<id>` (one of the harness's own), only when the person picked one. */
  mode?: string
  /** Loads the page the session opens on (its route's code and first reads) while the turn starts. */
  preload?(sessionId: string): Promise<unknown>
}

export type StartOutcome =
  /**
   * The session is open and its first turn was sent (or refused before it ran: then the text is the session's own
   * draft, and the refusal was announced). `ready` settles once its page can show it (the directory knows the harness
   * agent, `preload` is done).
   */
  | { kind: 'started'; sessionId: string; ready: Promise<unknown> }
  /** No message: nothing was opened. */
  | { kind: 'empty' }
  /** A message too long to send (its words): nothing was opened. */
  | { kind: 'tooLong'; text: string }
  /** The repository won't do (`repoWords`, announced): nothing was opened. */
  | { kind: 'repo'; words: RepoWords }
  /** The open was refused or failed, in words. A 401 (`status`) is the app's sign-in path: say nothing. */
  | { kind: 'failed'; failure: OpenSessionFailure }
  /** A start is already in flight (a double click): this one did nothing. */
  | { kind: 'busy' }

/** The coding sessions of a harness the chat list holds now, and when that was: an open's "before". */
interface Listed {
  before: ReadonlySet<string>
  at: number
}

/** A session to send the first message into: just opened, or found in the list after an unclear open. */
interface Opened {
  sessionId: string
  agentId: string
  harness?: string
  runtimeState?: string
  /** Found in the chat list (it holds the row already). */
  listed?: boolean
}

function listedNow(client: QueryClient, harnessId: string): Listed {
  const before = new Set(
    sessionRows(client.getQueryData(chatKeys.list))
      .filter((r) => chatKind(r) === 'coding' && r.harness === harnessId)
      .map((r) => r.session_id),
  )
  return { before, at: Date.now() }
}

/**
 * A coding session of this harness that appeared since `since`: the chat list read again, then a session it didn't
 * hold then, created no earlier than the click (give or take the clocks). Null when there is none or the list can't
 * be read.
 */
async function findOpened(
  client: QueryClient,
  harnessId: string,
  since: Listed,
): Promise<Opened | null> {
  await readChatSessionsNow(client).catch(() => undefined)
  const row = sessionRows(client.getQueryData(chatKeys.list)).find(
    (r) =>
      chatKind(r) === 'coding' &&
      r.harness === harnessId &&
      !!r.agent_id &&
      !since.before.has(r.session_id) &&
      Date.parse(r.created_at) >= since.at - tuning.OPEN_SESSION_CLOCK_SLACK_MS,
  )
  return row?.agent_id ? { sessionId: row.session_id, agentId: row.agent_id, listed: true } : null
}

/**
 * `start` opens a session and sends its first message; `starting` is true meanwhile. Keep one per launcher: it
 * remembers an open that got no clear answer, so the next try looks for that session before it opens another.
 */
export function useStartCodingSession(userId: string) {
  const client = useQueryClient()
  const registry = useChatRegistry(userId)
  const openSession = useOpenCodingSession()
  // Set before the first await, so a double click can't open two sessions.
  const opening = useRef(false)
  const [starting, setStarting] = useState(false)
  /**
   * An open that got no clear answer (`OpenSessionFailure.unclear`, or a session that named no agent): the server may
   * have opened the session all the same. What the list held before it, so the next try looks for it first.
   */
  const unclearOpen = useRef<Listed | null>(null)

  /** Open a session, or find the one an earlier unclear open left. Never opens a second. */
  const openOrFind = async (
    harness: HarnessName,
    repo: string,
    mode: string | undefined,
  ): Promise<Opened | OpenSessionFailure> => {
    const name = targetIdentity({ kind: 'coding', harness }).name
    // What the list holds before the open: a page that never read it reads it first, so a session opened earlier (in
    // another tab, the CLI) is never taken for this one.
    if (!unclearOpen.current) await ensureChatSessions(client).catch(() => undefined)
    const since = unclearOpen.current ?? listedNow(client, harness.id)
    if (unclearOpen.current) {
      const earlier = await findOpened(client, harness.id, since)
      if (earlier) {
        unclearOpen.current = null
        return earlier
      }
    }
    try {
      const session = await openSession.mutateAsync({
        harness: harness.id,
        ...(repo ? { repo } : {}),
        ...(mode ? { mode } : {}),
      })
      unclearOpen.current = null
      if (session.agent_id)
        return {
          sessionId: session.session_id,
          agentId: session.agent_id,
          harness: session.harness ?? harness.id,
          runtimeState: session.runtime_state,
        }
    } catch (err) {
      const failure = openSessionFailure(err, { id: harness.id, name })
      // A refusal is clear: no session was opened. A 401 takes the app's sign-in path (the mutation cache's handler).
      if (!failure.unclear) {
        unclearOpen.current = null
        return failure
      }
    }
    // No clear answer, or a session that names no agent to send to: look for it in the list before anything else.
    const found = await findOpened(client, harness.id, since)
    unclearOpen.current = found ? null : since
    return found ?? openSessionFailure(null, { id: harness.id, name })
  }

  const start = async ({
    harness,
    text,
    repo,
    mode,
    preload,
  }: StartInput): Promise<StartOutcome> => {
    if (opening.current) return { kind: 'busy' }
    if (!text) return { kind: 'empty' }
    // What the turn would be refused for before anything is sent, checked first: a session opened for a message that
    // is never sent is left empty.
    const tooLong = tooLongToSend(text)
    if (tooLong) return { kind: 'tooLong', text: sendErrorText(tooLong) ?? '' }
    const repoValue = repo.trim()
    const words = repoWords(repoValue)
    if (words) {
      announce(words.fixLabel ? `${words.text} ${words.fixLabel}` : words.text)
      return { kind: 'repo', words }
    }
    opening.current = true
    setStarting(true)
    announce(copy.phaseStartingHarness(targetIdentity({ kind: 'coding', harness }).name))
    try {
      const opened = await openOrFind(harness, repoValue, mode)
      if (!('sessionId' in opened)) {
        // Sessions off or not set up, or the harness gone: the catalog changed, so read it again.
        const off = opened.key === 'sessionsDisabled' || opened.key === 'notReady'
        if (off || opened.refetchHarnesses)
          void client.invalidateQueries({ queryKey: codingSessionKeys.harnesses })
        return { kind: 'failed', failure: opened }
      }
      const { sessionId, agentId } = opened
      // `POST /api/sessions` wrote the chat's row (sessions/model.rs `SessionStore::create`); the list's shape of it. A
      // session found in the list after an unclear open is there already.
      const at = new Date().toISOString()
      if (!opened.listed)
        upsertSessionRow(client, {
          session_id: sessionId,
          agent_id: agentId,
          agent_url: null,
          title: CODING_SESSION_TITLE,
          created_at: at,
          updated_at: at,
          agent_name: null,
          harness: opened.harness ?? harness.id,
          runtime_state: opened.runtimeState ?? null,
        })
      void client.invalidateQueries({ queryKey: chatKeys.history(sessionId) })
      void client.invalidateQueries({ queryKey: codingSessionKeys.list })
      // The session's page finds the chat's target in the directory, and a first session's harness agent is new to it:
      // read it again (and load the page) while the turn starts.
      const ready = Promise.all([
        client.invalidateQueries({ queryKey: agentKeys.directory, exact: true }),
        preload?.(sessionId),
      ])
      try {
        await registry.send({
          sessionId,
          agentId,
          text,
          coding: true,
          transcript: CODING_TRANSCRIPT,
        })
      } catch (err) {
        // Refused before anything was sent: the session exists, so its own composer gets the text back.
        writeDraft(userId, sessionId, text)
        announce(sendErrorText(err) ?? copy.openSession.failed)
      }
      return { kind: 'started', sessionId, ready }
    } finally {
      opening.current = false
      setStarting(false)
    }
  }

  return { start, starting }
}
