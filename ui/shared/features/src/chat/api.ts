/**
 * Chat queries and mutations (plan §5). Facts that shape them:
 * - Lists and history are keyset-paged; history's first page is the newest, ascending, and
 *   older pages come from `prev_cursor` (chat/routes.rs:611).
 * - The app's global `refetchOnWindowFocus` is off; chat queries opt in (EN21).
 * - Responses mix envelopes and bare bodies; normalize.ts owns that.
 */
import {
  infiniteQueryOptions,
  useInfiniteQuery,
  useMutation,
  useQuery,
  useQueryClient,
  type InfiniteData,
  type QueryClient,
} from '@tanstack/react-query'
import { createLimiter } from '@nasiko/features/observability/limiter'
import { ApiError, apiData, apiFetch, withQuery } from '@nasiko/data-access/client'
import { flowAgents, type FlowDetail } from './activity'
import { unwrapMessagesPage, unwrapPending, unwrapSession, unwrapSessionsPage } from './normalize'
import { codingSessionKeys } from './coding/api'
import { chatKeys } from './keys'
import { forgetSessionLookup } from './sessionLookup'
import { tuning } from './tuning'
import { signInGeneration } from '@nasiko/app-core/session'
import type {
  ChatMessage,
  ChatSessionRow,
  CursorPage,
  FilePart,
  HitlDto,
  MessagesPage,
  SaveMessageBody,
} from './types'

const SESSIONS = '/api/chat/sessions'
const LIST_PAGE = 50
const HISTORY_PAGE = 100

export { chatKeys }

const sessionsQuery = infiniteQueryOptions({
  queryKey: chatKeys.list,
  queryFn: async ({ pageParam, signal }) =>
    unwrapSessionsPage(
      await apiFetch(withQuery(SESSIONS, { limit: LIST_PAGE, cursor: pageParam ?? undefined }), {
        signal,
      }),
    ),
  initialPageParam: null as string | null,
  getNextPageParam: (last) => (last.has_more ? last.next_cursor : undefined),
  staleTime: 15_000,
  meta: { path: SESSIONS },
})

export function useChatSessions() {
  return useInfiniteQuery({ ...sessionsQuery, refetchOnWindowFocus: true })
}

const historyQuery = (sessionId: string) =>
  infiniteQueryOptions({
    queryKey: chatKeys.history(sessionId),
    queryFn: async ({ pageParam, signal }) =>
      unwrapMessagesPage(
        await apiFetch(
          withQuery(`${SESSIONS}/${encodeURIComponent(sessionId)}/messages`, {
            limit: HISTORY_PAGE,
            prev_cursor: pageParam ?? undefined,
          }),
          { signal },
        ),
      ),
    initialPageParam: null as string | null,
    // "Older" is the next page to load: the server's prev_cursor walks back in time.
    getNextPageParam: (last) => (last.has_more ? last.prev_cursor : undefined),
  })

/** The chat routes' prefetch (plan §8 Phase 3): the rail's first page, and the open chat's newest history page. */
/**
 * The list as the server has it now, for code that must know (whether an open that got no clear answer created a
 * session): its loaded pages read again, or its first page when nothing holds it yet.
 */
export const readChatSessionsNow = (client: QueryClient) =>
  client.getQueryData(chatKeys.list)
    ? client.refetchQueries({ queryKey: chatKeys.list, exact: true })
    : client.fetchInfiniteQuery(sessionsQuery)

/** The list, from the cache when it holds it, else read once. */
export const ensureChatSessions = (client: QueryClient) =>
  client.ensureInfiniteQueryData(sessionsQuery)

export function prefetchChat(client: QueryClient, sessionId?: string) {
  void client.prefetchInfiniteQuery(sessionsQuery)
  if (sessionId) void client.prefetchInfiniteQuery(historyQuery(sessionId))
}

export function useChatHistory(sessionId: string | undefined) {
  return useInfiniteQuery({
    ...historyQuery(sessionId ?? ''),
    enabled: !!sessionId,
    refetchOnWindowFocus: true,
    // While a request is pending, poll so an expiry turns the card into a receipt (DS4).
    refetchInterval: (query) =>
      query.state.data?.pages.some((p) => p.hitl.some((h) => h.status === 'pending'))
        ? tuning.PENDING_POLL_MS
        : false,
    meta: { path: `${SESSIONS}/:id/messages` },
  })
}

/** All loaded pages, newest page first (the order useInfiniteQuery keeps). */
export const historyPages = (data: InfiniteData<MessagesPage> | undefined): MessagesPage[] =>
  data?.pages ?? []

export function sessionRows(
  data: InfiniteData<CursorPage<ChatSessionRow>> | undefined,
): ChatSessionRow[] {
  const seen = new Set<string>()
  const out: ChatSessionRow[] = []
  for (const p of data?.pages ?? [])
    for (const r of p.data)
      if (!seen.has(r.session_id)) {
        seen.add(r.session_id)
        out.push(r)
      }
  return out
}

/** Put a row at the top of the loaded list (a new chat appears before its first reply, NAS-432). */
export function upsertSessionRow(client: QueryClient, row: ChatSessionRow) {
  client.setQueryData<InfiniteData<CursorPage<ChatSessionRow>>>(chatKeys.list, (prev) => {
    if (!prev)
      return {
        pages: [{ data: [row], has_more: false, next_cursor: null, prev_cursor: null }],
        pageParams: [null],
      }
    const pages = prev.pages.map((p) => ({
      ...p,
      data: p.data.filter((r) => r.session_id !== row.session_id),
    }))
    pages[0] = { ...pages[0], data: [row, ...pages[0].data] }
    return { ...prev, pages }
  })
}

export function removeSessionRow(client: QueryClient, sessionId: string) {
  client.setQueryData<InfiniteData<CursorPage<ChatSessionRow>>>(
    chatKeys.list,
    (prev) =>
      prev && {
        ...prev,
        pages: prev.pages.map((p) => ({
          ...p,
          data: p.data.filter((r) => r.session_id !== sessionId),
        })),
      },
  )
}

export const createSession = async (
  body: {
    session_id: string
    agent_id?: string
    first_prompt: string
    mode?: string
    model?: string
    effort?: string
  },
  signal?: AbortSignal,
) =>
  unwrapSession(
    await apiFetch(SESSIONS, {
      method: 'POST',
      body: JSON.stringify(body),
      headers: { 'Content-Type': 'application/json' },
      signal,
    }),
  )

// ─── The model and effort of a chat ───────────────────────────────────────────────────────────────────────────────

interface ModelRef {
  provider: string
  model: string
}

/**
 * What a person may pick for a chat (`GET /api/chat/sessions/{id}/model`, and `GET /api/chat/model-options` before
 * the chat exists). `decided_by` says who settles the model: `you` (`models` is the list to pick from), `agent` (its
 * own model access runs, `default` is that model) or `none` (nothing to pick). `efforts` is filled only for a coding session whose harness takes an effort.
 */
export interface ChatModelView {
  decided_by: 'you' | 'agent' | 'none'
  models: ModelRef[]
  default: ModelRef | null
  efforts: string[]
  pick: { model: string | null; effort: string | null; model_available: boolean }
}

/** A field left out is left alone; null clears it back to the default. */
export interface ModelChange {
  model?: string | null
  effort?: string | null
}

export const modelKeys = {
  session: (sessionId: string) => ['chat', 'model', sessionId] as const,
  options: (agentId: string | null) => ['chat', 'model-options', agentId] as const,
}

const modelPath = (sessionId: string) => `${SESSIONS}/${encodeURIComponent(sessionId)}/model`

export const useChatModel = (sessionId: string) =>
  useQuery({
    queryKey: modelKeys.session(sessionId),
    queryFn: ({ signal }) => apiData<ChatModelView>(modelPath(sessionId), { signal }),
  })

/** A chat not created yet; `agentId` null is no agent chosen (the orchestrator picks one per message). */
export const useNewChatModel = (agentId: string | null) =>
  useQuery({
    queryKey: modelKeys.options(agentId),
    queryFn: ({ signal }) =>
      apiData<ChatModelView>(withQuery('/api/chat/model-options', { agent_id: agentId }), {
        signal,
      }),
  })

/** `onFailed` is hook-level, so a pick that fails after the control unmounted is still reported. */
export function useSetChatModel(sessionId: string, onFailed?: (error: Error) => void) {
  const client = useQueryClient()
  return useMutation({
    mutationFn: (change: ModelChange) =>
      apiData<ChatModelView>(modelPath(sessionId), {
        method: 'PUT',
        body: JSON.stringify(change),
        headers: { 'Content-Type': 'application/json' },
      }),
    // The answer is the new view, so the control shows what the server says without another read.
    onSuccess: (view) => client.setQueryData(modelKeys.session(sessionId), view),
    onError: onFailed,
  })
}

/**
 * Upload this turn's attachments (`POST /api/chat/sessions/{id}/files`, multipart). The rows come
 * back unattached: `saveMessage` claims them onto the user row by id, and the dispatch names the
 * same ids so the server can hand the bytes to the agent.
 *
 * One request for the batch, since the server's own limit (10 files) is the batch limit, and a
 * partial failure rolls every file in it back — so this either attaches all of them or none.
 * The response is the raw `chat_message_files` rows; the transcript's shape is `FilePart`.
 */
export async function uploadChatFiles(
  sessionId: string,
  files: readonly File[],
  signal?: AbortSignal,
): Promise<FilePart[]> {
  const form = new FormData()
  for (const f of files) form.append('files', f, f.name)
  const rows = await apiFetch<ChatMessageFileRow[]>(
    `${SESSIONS}/${encodeURIComponent(sessionId)}/files`,
    // No deadline: the shared 30 s one is sized for JSON reads, and 50 MB on a slow link is not
    // a hung request. The turn's own abort signal still ends it (navigation away, user switch).
    { method: 'POST', body: form, signal, timeout: 0 },
  )
  return (Array.isArray(rows) ? rows : []).map((r) => ({
    id: r.id,
    name: r.filename,
    size: r.size_bytes,
    mime: r.mime_type,
  }))
}

/**
 * Ask the agent for the reply to a direct chat's failed last turn (`POST /api/chat/sessions/{id}/collect`,
 * `oss/server/src/chat/collect.rs`): a durable agent finishes a task cut off by a restart, and the server
 * writes its reply over the failed turn. True once history holds the reply. The server waits up to 75 s
 * for the task to settle, so this sets no deadline of its own.
 */
export async function collectReply(sessionId: string): Promise<boolean> {
  const body = await apiFetch<{ collected?: unknown }>(
    `${SESSIONS}/${encodeURIComponent(sessionId)}/collect`,
    { method: 'POST', timeout: 0 },
  )
  return body?.collected === true
}

/**
 * Dictation: `POST /api/transcribe` (`oss/server/src/transcribe.rs`, not in the OpenAPI spec), one multipart `file`,
 * answered `{text}` by OpenAI Whisper on the user's saved OpenAI key or the server's.
 */
export async function transcribe(audio: Blob, name: string): Promise<string> {
  const form = new FormData()
  form.append('file', audio, name)
  // No client deadline: the server's own 60 s HTTP client bounds the provider call.
  const body = await apiFetch<{ text?: unknown }>('/api/transcribe', {
    method: 'POST',
    body: form,
    timeout: 0,
  })
  return typeof body?.text === 'string' ? body.text.trim() : ''
}

export const useTranscribe = () =>
  useMutation({
    mutationFn: ({ audio, name }: { audio: Blob; name: string }) => transcribe(audio, name),
  })

/** `ChatMessageFile` (chat/models.rs), as the upload route returns it. */
interface ChatMessageFileRow {
  id: string
  filename: string
  mime_type: string
  size_bytes: number
}

export const saveMessage = (sessionId: string, body: SaveMessageBody) =>
  apiFetch<ChatMessage>(`${SESSIONS}/${encodeURIComponent(sessionId)}/messages`, {
    method: 'POST',
    body: JSON.stringify(body),
    headers: { 'Content-Type': 'application/json' },
  })

export function useRenameChat(sessionId: string) {
  const client = useQueryClient()
  return useMutation({
    mutationFn: (title: string) =>
      apiFetch<unknown>(`${SESSIONS}/${encodeURIComponent(sessionId)}`, {
        method: 'PUT',
        body: JSON.stringify({ title }),
        headers: { 'Content-Type': 'application/json' },
      }).then(unwrapSession),
    // PUT returns a bare ChatSession (no agent_name, is_coding_agent or rollups): merge only the
    // title into the list row, or the rail would lose the agent and a recorded chat its badge.
    onSuccess: (row) => {
      const list = client.getQueryData<InfiniteData<CursorPage<ChatSessionRow>>>(chatKeys.list)
      const prev = sessionRows(list).find((r) => r.session_id === sessionId)
      // With no list loaded (Code renames from its own list) there is nothing to merge into: a one-row list made of
      // the bare row would stand in for the whole list.
      if (prev || list)
        upsertSessionRow(
          client,
          prev ? { ...prev, title: row.title, updated_at: row.updated_at ?? prev.updated_at } : row,
        )
      // A coding session's title is its chat's: Code's list and the session read it from there.
      void client.invalidateQueries({ queryKey: codingSessionKeys.list })
      void client.invalidateQueries({ queryKey: codingSessionKeys.session(sessionId) })
    },
  })
}

/**
 * Forget a deleted chat wherever it is cached: the list's row, its history, the lookup past the rail's pages, and the
 * Sessions / trace page's Open chat probe (v1c §5.10).
 */
export function forgetChat(client: QueryClient, sessionId: string) {
  removeSessionRow(client, sessionId)
  client.removeQueries({ queryKey: chatKeys.history(sessionId) })
  // A chat found past the rail must not come back from the lookup cache.
  forgetSessionLookup(sessionId)
  client.removeQueries({ queryKey: chatKeys.lookup(sessionId) })
  client.removeQueries({ queryKey: chatKeys.probe(sessionId) })
}

export function useDeleteChat(sessionId: string) {
  const client = useQueryClient()
  return useMutation({
    mutationFn: () =>
      apiFetch<unknown>(`${SESSIONS}/${encodeURIComponent(sessionId)}`, { method: 'DELETE' }),
    onSuccess: () => forgetChat(client, sessionId),
  })
}

export type ResolveBody =
  | { answer: string | string[]; custom_answer?: string }
  | {
      decision: 'approve' | 'reject'
      scope?: 'once' | 'session'
      /** A coding agent approval's rejection only: why, which the agent reads with the next message. */
      note?: string
    }
  | { auth_action: 'start' | 'confirm' }

export function useResolveRequest(sessionId: string) {
  const client = useQueryClient()
  return useMutation({
    mutationFn: ({ id, body }: { id: string; body: ResolveBody }) =>
      apiFetch<HitlDto>(`/api/hitl/${encodeURIComponent(id)}/resolve`, {
        method: 'POST',
        body: JSON.stringify(body),
        headers: { 'Content-Type': 'application/json' },
      }),
    // The Waiting queue drops an answered request at once (v1c §5.9).
    onSettled: () =>
      Promise.all([
        client.invalidateQueries({ queryKey: chatKeys.history(sessionId) }),
        client.invalidateQueries({ queryKey: chatKeys.pendingAll }),
      ]),
  })
}

export function useCancelRequest(sessionId: string) {
  const client = useQueryClient()
  return useMutation({
    mutationFn: (id: string) =>
      apiFetch<HitlDto>(`/api/hitl/${encodeURIComponent(id)}/cancel`, { method: 'POST' }),
    onSettled: () =>
      Promise.all([
        client.invalidateQueries({ queryKey: chatKeys.history(sessionId) }),
        client.invalidateQueries({ queryKey: chatKeys.pendingAll }),
      ]),
  })
}

// ─── Routed attribution fallback (v1b §5.8) ───────────────────────────────────

/** At most FLOWS_IN_FLIGHT flows requests at once, however many replies scroll into view (E-A6). */
const flowsLimit = createLimiter(tuning.FLOWS_IN_FLIGHT)

/**
 * The agents a saved routed reply used, from `GET /api/flows/{trace_id}` (names and order only,
 * G-2). Fetched only when `enabled` (the reply is on screen); a flow never changes once done.
 */
export function useFlowAgents(traceId: string | null | undefined, enabled: boolean) {
  const client = useQueryClient()
  return useQuery({
    queryKey: chatKeys.flows(traceId),
    enabled: enabled && !!traceId,
    staleTime: Infinity,
    // A fan-out through flowsLimit: a failing server gets one request per reply, not three.
    retry: false,
    queryFn: async ({ signal }) => {
      // `enabled` needs a trace id, and nothing refetches this query by hand.
      if (!traceId) throw new Error('[chat] flows query ran without a trace id')
      const detail = await flowsLimit(signal, () =>
        apiFetch<FlowDetail>(`/api/flows/${encodeURIComponent(traceId)}`, { signal }),
      )
      const cached = client
        .getQueryCache()
        .findAll({ queryKey: chatKeys.flowsAll })
        .filter((q) => q.state.status === 'success')
      // Oldest first out (NE-14).
      if (cached.length >= tuning.FLOWS_CACHE_MAX) {
        for (const q of cached
          .sort((a, b) => a.state.dataUpdatedAt - b.state.dataUpdatedAt)
          .slice(0, cached.length - tuning.FLOWS_CACHE_MAX + 1))
          client.removeQueries({ queryKey: q.queryKey, exact: true })
      }
      return flowAgents(detail.steps ?? [])
    },
  })
}

/** The one-row read `useChatProbe` makes; Open chat's Copy details quotes it. */
export const probePath = (sessionId: string) =>
  withQuery(`${SESSIONS}/${encodeURIComponent(sessionId)}/messages`, { limit: 1 })

export type ChatProbe =
  | { state: 'probing' }
  | { state: 'yours' }
  | { state: 'absent' }
  | { state: 'error'; error: unknown; retry(): void }

/**
 * Is this Sessions id one of my chats? (v1c §5.10, v1b G-7) A Sessions row id is a chat id (§2.4), and the
 * messages route answers 404 for a missing chat and for another user's (no superuser bypass, §2.2: `chat/routes.rs`
 * `list_messages` checks `user_id` only, cb3aaf0c), so a
 * one-row read tells them apart. Asked only when `enabled`, never for `weave_` ids; cached for the page's
 * life; a 404 is final (the client default never retries a 4xx). The 401 handling is the app's shared one.
 */
export function useChatProbe(sessionId: string, enabled: boolean): ChatProbe {
  const asked = enabled && !sessionId.startsWith('weave_')
  const q = useQuery({
    queryKey: chatKeys.probe(sessionId),
    queryFn: ({ signal }) => apiFetch<unknown>(probePath(sessionId), { signal }).then(() => true),
    enabled: asked,
    staleTime: Infinity,
    meta: { path: `${SESSIONS}/:id/messages` },
  })
  if (!asked) return { state: 'absent' }
  if (q.data) return { state: 'yours' }
  if (q.error instanceof ApiError && q.error.status === 404) return { state: 'absent' }
  if (q.isError) return { state: 'error', error: q.error, retry: () => void q.refetch() }
  return { state: 'probing' }
}

/** Backoff after failed pending polls (v1c §5.9, E6): PENDING_POLL_MS (30 s), then twice it, then four times. */
export const pendingInterval = (failures: number) =>
  tuning.PENDING_POLL_MS * [1, 2, 4][Math.min(failures, 2)]

/**
 * Consecutive failed polls per user. TanStack Query 5 resets `fetchFailureCount` when each fetch starts, so with
 * `retry: false` it never passes 1: the count lives here instead, and a success zeroes it.
 */
const pendingFailures = new Map<string, number>()

/** Cleared with the chat registry (sign out, user switch, test cleanup). */
export const resetPendingBackoff = () => pendingFailures.clear()

/**
 * The Waiting queue's poll (v1c §5.9, NE-13, E6): one query per user, mounted by the chat layout so it runs on
 * every chat route, polling only while the tab is visible. One poll is one request (`retry: false`); after
 * failures the interval backs off (`pendingFailures`), and a success resets it. It also refetches on focus
 * (an opt-in over the app default), after an answer or dismissal, and on a pause frame (the registry wiring).
 * Each result carries the sign-in generation it was fetched under; a stale one is ignored (E2).
 */
export function usePendingRequests(userId: string, enabled = true) {
  return useQuery({
    queryKey: chatKeys.pending(userId),
    enabled,
    queryFn: async ({ signal }) => {
      const generation = signInGeneration()
      try {
        const body = await apiFetch<unknown>('/api/hitl/pending', { signal })
        pendingFailures.set(userId, 0)
        return { items: unwrapPending(body), generation }
      } catch (err) {
        // A poll cancelled by a refresh (resolve, cancel, a new pause) isn't a failure: no backoff.
        if (!signal.aborted) pendingFailures.set(userId, (pendingFailures.get(userId) ?? 0) + 1)
        throw err
      }
    },
    retry: false,
    refetchInterval: () => pendingInterval(pendingFailures.get(userId) ?? 0),
    refetchIntervalInBackground: false,
    refetchOnWindowFocus: true,
    meta: { path: '/api/hitl/pending' },
  })
}
