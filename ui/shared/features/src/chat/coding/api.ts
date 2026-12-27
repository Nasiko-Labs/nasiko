/**
 * Coding sessions (oss/docs/HARNESS_SESSIONS.md §1, §4): the harness catalog, the caller's sessions, opening a session
 * and reading one back. Keys start with `coding-sessions`; `['harnesses', …]` belongs to the local coding-agent usage
 * feature (`features/harnesses`), an unrelated read.
 */
import {
  infiniteQueryOptions,
  queryOptions,
  useInfiniteQuery,
  useMutation,
  useMutationState,
  useQuery,
  useQueryClient,
  type InfiniteData,
  type QueryClient,
} from '@tanstack/react-query'
import { apiData, apiFetch, fetchApi, withQuery } from '@nasiko/data-access/client'
import { tuning } from '../tuning'
import {
  codingSessionSchema,
  codingSessionsPageSchema,
  harnessesSchema,
  listeningPortsSchema,
  subagentTranscriptSchema,
  wokenSchema,
  type CodingSession,
  type CodingSessionsPage,
  type Harness,
  type ListeningPorts,
  type OpenCodingSession,
  type SubagentTranscript,
  type Woken,
} from './types'

const HARNESSES = '/api/harnesses'
const SESSIONS = '/api/sessions'
/** Sessions per page of `GET /api/sessions` (the server's default; it allows 1-200). */
const LIST_PAGE = 50

export const codingSessionKeys = {
  all: ['coding-sessions'] as const,
  harnesses: ['coding-sessions', 'harnesses'] as const,
  /** The caller's sessions (`GET /api/sessions`), newest activity first. */
  list: ['coding-sessions', 'list'] as const,
  session: (sessionId: string) => ['coding-sessions', 'session', sessionId] as const,
  /** One subagent's transcript, read from the session's sandbox. */
  transcript: (sessionId: string, subagentId: string) =>
    ['coding-sessions', 'transcript', sessionId, subagentId] as const,
  /** The session's asks to stop a subagent (mutations, kept a while after the map closes). */
  stops: (sessionId: string) => ['coding-sessions', 'stop-subagent', sessionId] as const,
  /** The ports listening in the session's sandbox, as read after its turn that ended `after`. */
  ports: (sessionId: string, after: string | null) =>
    ['coding-sessions', 'ports', sessionId, after] as const,
}

const harnessesQuery = queryOptions({
  queryKey: codingSessionKeys.harnesses,
  queryFn: ({ signal }) => apiData<Harness[]>(HARNESSES, { signal, schema: harnessesSchema }),
  staleTime: tuning.HARNESSES_STALE_MS,
  meta: { path: HARNESSES },
})

/**
 * The harnesses a coding session can be opened on. Empty while sessions are turned off or not set up on this server
 * (`sessions::readiness`), and then nothing offers a coding session. After an open refused `unknown_harness`, refetch
 * it (`invalidateQueries({ queryKey: codingSessionKeys.harnesses })`). `enabled`: a chat page reads it only for a coding
 * session's chat, to name its harness.
 */
export const useHarnesses = (enabled = true) => useQuery({ ...harnessesQuery, enabled })

const sessionsQuery = infiniteQueryOptions({
  queryKey: codingSessionKeys.list,
  queryFn: ({ pageParam, signal }) =>
    apiFetch<CodingSessionsPage>(
      withQuery(SESSIONS, { limit: LIST_PAGE, cursor: pageParam ?? undefined }),
      { signal, schema: codingSessionsPageSchema },
    ),
  initialPageParam: null as string | null,
  getNextPageParam: (last) => (last.has_more ? last.next_cursor : undefined),
  staleTime: 15_000,
  meta: { path: SESSIONS },
})

/**
 * The caller's own coding sessions, newest activity first, a page at a time. Read again when the window regains focus
 * (a sandbox sleeps on its own) and after every turn (`invalidateChat` invalidates it with the chat).
 */
export const useCodingSessions = () =>
  useInfiniteQuery({ ...sessionsQuery, refetchOnWindowFocus: true })

/** The loaded pages' sessions, once each (a session that moved up between pages is kept where it was first seen). */
export function codingSessionRows(
  data: InfiniteData<CodingSessionsPage> | undefined,
): CodingSession[] {
  const seen = new Set<string>()
  const out: CodingSession[] = []
  for (const p of data?.pages ?? [])
    for (const s of p.data)
      if (!seen.has(s.session_id)) {
        seen.add(s.session_id)
        out.push(s)
      }
  return out
}

/** Code's pages on hover or touch intent (their route loaders): the catalog and the caller's sessions. */
export function prefetchCode(client: QueryClient) {
  void client.prefetchQuery(harnessesQuery)
  void client.prefetchInfiniteQuery(sessionsQuery)
}

/**
 * Opens a coding session: creates the caller's harness agent for `harness` if they have none and starts the session's
 * sandbox (in `mode`, when one was picked), answering `starting` (or `running`). The first message then goes to the returned `agent_id` under the
 * returned `session_id` as its `contextId`. A failure is the `ApiError`; `openSessionFailure` (errors.ts) words it.
 */
export const openCodingSession = (body: OpenCodingSession, signal?: AbortSignal) => {
  const repo = body.repo?.trim()
  return apiData<CodingSession>(SESSIONS, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    // `repo` and `mode` only when given: a session opened without a pick runs in the default mode.
    body: JSON.stringify({
      harness: body.harness,
      ...(repo ? { repo } : {}),
      ...(body.mode ? { mode: body.mode } : {}),
    }),
    signal,
    schema: codingSessionSchema,
  })
}

/**
 * `openCodingSession` as a mutation, so a 401 takes the app's sign-in path and a plan refusal is noted like any other
 * write's (`app-core/queryClient.ts`). Never retried: a repeat could open a second session.
 */
export const useOpenCodingSession = () =>
  useMutation({ mutationFn: (body: OpenCodingSession) => openCodingSession(body) })

/**
 * Cancels a coding turn: JSON-RPC `tasks/cancel {id: taskId}` to the agent proxy, `POST /api/agents/{agentId}` (the
 * user's harness agent), never to dispatch, whose 30-a-minute chat budget it would spend (HARNESS_SESSIONS.md §3
 * "Tasks"). The server answers once the turn has wound down, within about 12 s: the Task, `canceled`; a turn that
 * already ended is a JSON-RPC error with HTTP 200 (`-32002`), which leaves nothing to do either. Resolves to the body.
 */
export const cancelCodingTask = (
  agentId: string,
  taskId: string,
  rpcId: string,
  signal?: AbortSignal,
) =>
  apiFetch<unknown>(`/api/agents/${encodeURIComponent(agentId)}`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({
      jsonrpc: '2.0',
      id: rpcId,
      method: 'tasks/cancel',
      params: { id: taskId },
    }),
    signal,
    timeout: tuning.CANCEL_TASK_TIMEOUT_MS,
  })

/**
 * Reads a coding turn that is already running: JSON-RPC `tasks/resubscribe {id: taskId}` to the agent proxy, `POST
 * /api/agents/{agentId}`, never to dispatch (the same reason as `cancelCodingTask`). The answer is the turn's frames
 * as SSE, from the moment it subscribes onward (HARNESS_SESSIONS.md §3 "Tasks"), or, when there is nothing to join, a
 * JSON-RPC error with HTTP 200: `-32001` for a turn that already ended, `-32603` with `data.retryable` for one this
 * server is still starting. The raw response: the turn engine reads it as it reads a stream it started.
 */
export const resubscribeCodingTask = (
  agentId: string,
  taskId: string,
  rpcId: string,
  signal?: AbortSignal,
) =>
  fetchApi(`/api/agents/${encodeURIComponent(agentId)}`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', Accept: 'text/event-stream' },
    body: JSON.stringify({
      jsonrpc: '2.0',
      id: rpcId,
      method: 'tasks/resubscribe',
      params: { id: taskId },
    }),
    signal,
  })

/** `GET /api/sessions/{id}`, a plain async call (Stop reads `running_turn_id` from it outside React). */
export const readCodingSession = (sessionId: string, signal?: AbortSignal) =>
  apiData<CodingSession>(`${SESSIONS}/${encodeURIComponent(sessionId)}`, {
    signal,
    schema: codingSessionSchema,
  })

/**
 * One of the caller's coding sessions. Someone else's, or none, is a 404 `session_not_found`, which is final: the
 * client's default retry never repeats a 4xx. Read again when the window regains focus (the sandbox sleeps on its own
 * after its idle time) and after each turn (`invalidateChat` invalidates it with the chat).
 */
export const useCodingSession = (
  sessionId: string,
  enabled = true,
  pollMs: number | false = false,
) =>
  useQuery({
    queryKey: codingSessionKeys.session(sessionId),
    queryFn: ({ signal }) => readCodingSession(sessionId, signal),
    enabled,
    refetchInterval: pollMs,
    refetchOnWindowFocus: true,
    meta: { path: `${SESSIONS}/:id` },
  })

const sessionPath = (sessionId: string) => `${SESSIONS}/${encodeURIComponent(sessionId)}`
/** A subagent's own path under its session. Its id is the harness's, which may hold a `:` (Codex's), so it is encoded. */
const subagentPath = (sessionId: string, subagentId: string) =>
  `${sessionPath(sessionId)}/subagents/${encodeURIComponent(subagentId)}`

/**
 * `POST …/wake`: starts a suspended session's sandbox without a message. The session's own read and Code's list are
 * read again so the header's state follows. Code's Files panel and a subagent's transcript wake through it.
 */
export function useWakeSession(sessionId: string) {
  const client = useQueryClient()
  return useMutation({
    mutationFn: () =>
      apiData<Woken>(`${sessionPath(sessionId)}/wake`, { method: 'POST', schema: wokenSchema }),
    onSettled: () =>
      Promise.all([
        client.invalidateQueries({ queryKey: codingSessionKeys.session(sessionId) }),
        client.invalidateQueries({ queryKey: codingSessionKeys.list }),
      ]),
  })
}

/**
 * `POST …/steer {text}`: a message for the turn running now, which Claude Code and Codex fold into it. `202 {message_id,
 * turn_task_id}` once the agent took it; `409 turn_not_running` (send it as a new message) or `409 steering_unsupported`.
 * A mutation, never retried.
 */
export const useSteerTurn = (sessionId: string) =>
  useMutation({
    mutationFn: (text: string) =>
      apiData<{ message_id: string; turn_task_id: string }>(`${sessionPath(sessionId)}/steer`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ text }),
      }),
  })

type Steered = { id: string; text: string }

/**
 * `list` plus the running turn's `steered {message_id, text}` event in a raw frame (the agent took a message sent while
 * it worked), for the turn engine (`ChatDeps.steered`). Only a frame naming it is parsed again.
 */
export function withSteered(
  list: readonly Steered[] | undefined,
  data: string,
): readonly Steered[] | undefined {
  if (!data.includes('"steered"')) return list
  let found = null as Steered | null
  try {
    JSON.parse(data, (_key, v: unknown) => {
      const e = v as { event?: unknown; message_id?: unknown; text?: unknown } | null
      if (e?.event === 'steered' && typeof e.message_id === 'string' && typeof e.text === 'string')
        found = { id: e.message_id, text: e.text }
      return v
    })
  } catch {
    // An unreadable frame: the reducer counts it.
  }
  return found ? [...(list ?? []), found] : list
}

/** A subagent to stop, and its title (what is said of it). */
export interface StopSubagent {
  id: string
  title: string
}

/**
 * `POST …/subagents/{id}/stop`: asks the agent to stop one of its subagents (ACP `session/cancel` naming it, sent by
 * whichever replica holds the session's background phase). `202 {subagent_id, state: "stopping"}` once asked; the
 * subagent's own events then say it stopped. `404 subagent_not_found`, `409 subagent_not_running`. A mutation, never
 * retried. Its outcome is told on the hook (`asked`, `failed`), not per call, so it is told even when the view that
 * asked has closed meanwhile.
 */
export const useStopSubagent = (
  sessionId: string,
  on: { asked(title: string): void; failed(error: Error, title: string): void },
) =>
  useMutation({
    mutationKey: codingSessionKeys.stops(sessionId),
    mutationFn: ({ id }: StopSubagent) =>
      apiFetch<unknown>(`${subagentPath(sessionId, id)}/stop`, { method: 'POST' }),
    onSuccess: (_answer, { title }) => on.asked(title),
    onError: (error, { title }) => on.failed(error, title),
  })

/** The subagents this session was asked to stop (a `202`) in this tab lately, by id: each reads "Stopping…" until it stops. */
export const useAskedToStop = (sessionId: string): readonly string[] =>
  useMutationState({
    filters: { mutationKey: codingSessionKeys.stops(sessionId), status: 'success' },
    select: (m) => (m.state.variables as StopSubagent | undefined)?.id ?? '',
  })

/**
 * One subagent's whole conversation as its harness keeps it in the session's sandbox, masked and cut to a budget.
 * Never wakes the sandbox: a suspended one is `409 sandbox_not_running` (Wake, then read again); OpenCode's are `404
 * transcript_unavailable`. Read when asked for, and never retried by the client's default: each refusal is final until
 * the person acts.
 */
export const useSubagentTranscript = (
  sessionId: string,
  subagentId: string,
  /** After a Wake: read again this often until the sandbox runs (a poll, so its next tick is the retry). */
  pollMs: number | false = false,
) =>
  useQuery({
    queryKey: codingSessionKeys.transcript(sessionId, subagentId),
    refetchInterval: pollMs,
    queryFn: ({ signal }) =>
      apiData<SubagentTranscript>(`${subagentPath(sessionId, subagentId)}/transcript`, {
        signal,
        schema: subagentTranscriptSchema,
      }),
    retry: false,
    meta: { path: '/api/sessions/:id/subagents/:subagent_id/transcript' },
  })

/**
 * The ports listening in the session's sandbox (`GET …/ports`), for an OpenCode session: what it starts with `&` (a dev
 * server) nothing else reports. Read once per turn that ended (`after`, the session's `last_turn_at`, is in the key) and
 * again when the agent map opens (`refetch`); never polled. Anything but a list (a sleeping sandbox's `409
 * sandbox_not_running`, a shim from before the route, a failure) reads as nothing listening: no error to show.
 */
export const useListeningPorts = (sessionId: string, enabled: boolean, after: string | null) =>
  useQuery({
    queryKey: codingSessionKeys.ports(sessionId, after),
    queryFn: ({ signal }) =>
      apiData<ListeningPorts>(`${sessionPath(sessionId)}/ports`, {
        signal,
        schema: listeningPortsSchema,
      })
        .then((listed) => listed.ports.map((p) => p.port))
        .catch((): number[] => []),
    enabled,
    retry: false,
    staleTime: Infinity,
    refetchOnWindowFocus: false,
    meta: { path: '/api/sessions/:id/ports' },
  })

export type { CodingSession, Harness, SubagentTranscript, Woken }
