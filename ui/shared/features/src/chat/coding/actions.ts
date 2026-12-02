/**
 * A coding session's actions (oss/docs/HARNESS_SESSIONS.md §4), the same wherever they are offered (Code's list and
 * rail, the workspace header): Suspend its sandbox (`POST /api/sessions/{id}/suspend`) and Delete it
 * (`DELETE /api/sessions/{id}`, the one delete every place uses; the server runs the same delete for
 * `DELETE /api/chat/sessions/{id}` of a harness session). Rename is the chat's own (`chat/api.ts` `useRenameChat`): a
 * coding session's title is its chat's.
 *
 * Each action answers an outcome in words for the page to show and say (`announce()`): done, gone (a 404: deleted
 * elsewhere, its row dropped from every cache) or refused (`errors.ts` words it; nothing changed). Mutations, so a 401
 * still takes the app's sign-in path; never retried.
 */
import {
  useMutation,
  useQueryClient,
  type InfiniteData,
  type QueryClient,
} from '@tanstack/react-query'
import { ApiError, apiFetch } from '@nasiko/data-access/client'
import { forgetChat } from '../api'
import { copy } from '../copy'
import { deleteSessionFailure, suspendSessionFailure } from '../errors'
import { invalidateChat } from '../registry'
import { codingSessionKeys } from './api'
import type { CodingSessionsPage } from './types'

/** The actions' own words (menu items, the delete confirm), so every place that offers them says the same. */
export const sessionActionWords = copy.sessionActions

/** What an action came to, in words. */
export type SessionActionOutcome =
  /** `already`: a suspend another caller started was still finishing (202), so there is more to say than the state. */
  | { kind: 'done'; text: string; already?: boolean }
  /** The session no longer exists (404): it has been dropped from the lists. */
  | { kind: 'gone'; text: string }
  /** Nothing changed (409 `session_busy`, 502 `sandbox_error`, no answer…). */
  | { kind: 'refused'; text: string }

const sessionPath = (sessionId: string) => `/api/sessions/${encodeURIComponent(sessionId)}`

const isSuspending = (body: unknown) =>
  !!body &&
  typeof body === 'object' &&
  (body as { data?: { status?: unknown } }).data?.status === 'suspending'

/**
 * Suspend a session's sandbox: `204` once it is asleep (or there was nothing to suspend), `202`
 * `{data: {status: "suspending"}}` while another suspend is finishing. A failure is the `ApiError`.
 */
export const suspendCodingSession = async (
  sessionId: string,
): Promise<'suspended' | 'suspending'> =>
  isSuspending(await apiFetch<unknown>(`${sessionPath(sessionId)}/suspend`, { method: 'POST' }))
    ? 'suspending'
    : 'suspended'

/** Delete a session with its sandbox, token, attachments and archived messages: `204`. A failure is the `ApiError`. */
export const deleteCodingSession = (sessionId: string) =>
  apiFetch<unknown>(sessionPath(sessionId), { method: 'DELETE' })

/** Forget a session that is gone: its row in Code's list, its own read, and its chat everywhere Chat caches it. */
export function forgetCodingSession(client: QueryClient, sessionId: string) {
  client.setQueryData<InfiniteData<CodingSessionsPage>>(
    codingSessionKeys.list,
    (prev) =>
      prev && {
        ...prev,
        pages: prev.pages.map((p) => ({
          ...p,
          data: p.data.filter((s) => s.session_id !== sessionId),
        })),
      },
  )
  client.removeQueries({ queryKey: codingSessionKeys.session(sessionId) })
  forgetChat(client, sessionId)
}

const isNotFound = (err: unknown) => err instanceof ApiError && err.status === 404

/**
 * Suspend, as one call per session (`suspend(sessionId)`), and which session a suspend is running for. The session's
 * view, Code's list and the chat list are read again afterwards, whatever the answer; a 404 drops the session instead.
 */
export function useSuspendCodingSession() {
  const client = useQueryClient()
  const mutation = useMutation({
    mutationFn: suspendCodingSession,
    onSettled: (_r, err, sessionId) => {
      if (isNotFound(err)) forgetCodingSession(client, sessionId)
      else void invalidateChat(client, sessionId)
    },
  })
  const suspend = async (sessionId: string): Promise<SessionActionOutcome> => {
    const t = copy.sessionActions
    try {
      const r = await mutation.mutateAsync(sessionId)
      return r === 'suspending'
        ? { kind: 'done', text: t.alreadySuspending, already: true }
        : { kind: 'done', text: t.suspended }
    } catch (err) {
      const f = suspendSessionFailure(err)
      return { kind: f.gone ? 'gone' : 'refused', text: f.text }
    }
  }
  return { suspend, pendingId: mutation.isPending ? mutation.variables : undefined }
}

/**
 * Delete, as one call per session (`remove(sessionId)`), and which session a delete is running for. Done or gone, the
 * session is forgotten everywhere and Code's list is read again; a refusal changes nothing.
 */
export function useDeleteCodingSession() {
  const client = useQueryClient()
  const mutation = useMutation({
    mutationFn: deleteCodingSession,
    onSettled: (_r, err, sessionId) => {
      if (err && !isNotFound(err)) return
      forgetCodingSession(client, sessionId)
      void client.invalidateQueries({ queryKey: codingSessionKeys.list })
    },
  })
  const remove = async (sessionId: string): Promise<SessionActionOutcome> => {
    try {
      await mutation.mutateAsync(sessionId)
      return { kind: 'done', text: copy.sessionActions.deleted }
    } catch (err) {
      const f = deleteSessionFailure(err)
      return { kind: f.gone ? 'gone' : 'refused', text: f.text }
    }
  }
  return { remove, pendingId: mutation.isPending ? mutation.variables : undefined }
}
