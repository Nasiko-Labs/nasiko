/**
 * A harness session's mode: read it, and pick one for the next turn. The pick is a plain PUT, and the modes view is
 * read again after it, so the picker shows what the server says (including a pick held down by the agent's cap).
 */
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query'
import { apiData } from '@nasiko/data-access/client'
import { pickedSchema, sessionModesSchema, type Picked, type SessionModes } from './types'

export const sessionModeKeys = {
  modes: (sessionId: string) => ['harness-session', sessionId, 'modes'] as const,
  newSession: (agentId: string) => ['harness-agent', agentId, 'new-session-modes'] as const,
}

/**
 * The modes a new session on the caller's own harness agent would offer (`GET /api/harness-agents/{id}/modes`): the
 * New chat picker, before the first message creates the session. The pick then travels with the create
 * (`POST /api/chat/sessions` `mode`).
 */
export const useNewSessionModes = (agentId: string) =>
  useQuery({
    queryKey: sessionModeKeys.newSession(agentId),
    queryFn: ({ signal }) =>
      apiData<SessionModes>(`/api/harness-agents/${encodeURIComponent(agentId)}/modes`, {
        signal,
        schema: sessionModesSchema,
      }),
  })

const sessionPath = (sessionId: string, tail: string) =>
  `/api/sessions/${encodeURIComponent(sessionId)}/${tail}`

export const useSessionModes = (sessionId: string, enabled = true) =>
  useQuery({
    enabled,
    queryKey: sessionModeKeys.modes(sessionId),
    queryFn: ({ signal }) =>
      apiData<SessionModes>(sessionPath(sessionId, 'modes'), {
        signal,
        schema: sessionModesSchema,
      }),
  })

/**
 * `mode` is `agent:<id>`, one of the session's harness's modes (the server also takes a level name, which the picker
 * never sends: a bare name is read as a level first). `onFailed` is a hook-level callback, so a pick that
 * fails after the picker unmounted (the user moved on mid-save) is still reported: it did not apply.
 */
export function useSetSessionMode(sessionId: string, onFailed?: (error: Error) => void) {
  const qc = useQueryClient()
  return useMutation({
    mutationFn: (mode: string) =>
      apiData<Picked>(sessionPath(sessionId, 'mode'), {
        method: 'PUT',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ mode }),
        schema: pickedSchema,
      }),
    // Returned, so the mutation stays pending until the view is read again: the picker never flashes the old pick.
    onSuccess: () => qc.invalidateQueries({ queryKey: sessionModeKeys.modes(sessionId) }),
    onError: onFailed,
  })
}
