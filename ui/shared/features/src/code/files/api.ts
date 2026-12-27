/**
 * The Files panel's reads and writes on a coding session's workspace (oss/docs/HARNESS_SESSIONS.md, the sessions
 * table): a directory's entries, a file's text and version, saving an edit against that version, a download link, and
 * waking the session's sandbox. Keys sit under the session's own (`['coding-sessions', 'files', id, …]`), so one
 * invalidation refreshes the panel. None of them wakes a sleeping sandbox: that is `POST …/wake`, the person's choice.
 * A listing or content read carries `auto=1` unless the person asked for it (`asked.ts`).
 */
import {
  queryOptions,
  useMutation,
  useQueries,
  useQuery,
  type QueryClient,
  type QueryKey,
} from '@tanstack/react-query'
import { apiData, apiUrl, withQuery } from '@nasiko/data-access/client'
import { codingSessionKeys, readCodingSession } from '@nasiko/features/chat/coding/api'
import { noteAsked, takeAsked } from './asked'
import { tuning } from './tuning'
import {
  fileContentSchema,
  listingSchema,
  savedSchema,
  type FileContent,
  type Listing,
  type SaveFile,
} from './types'

/** Waking the session's sandbox is the session's own call (a subagent's transcript wakes through it too). */
export { useWakeSession } from '@nasiko/features/chat/coding/api'

const base = (sessionId: string) => `/api/sessions/${encodeURIComponent(sessionId)}`

export const filesKeys = {
  all: (sessionId: string) => ['coding-sessions', 'files', sessionId] as const,
  dir: (sessionId: string, path: string) =>
    ['coding-sessions', 'files', sessionId, 'dir', path] as const,
  content: (sessionId: string, path: string) =>
    ['coding-sessions', 'files', sessionId, 'content', path] as const,
}

/** A read's query: `auto=1` unless a click noted this key (`asked.ts`). */
const readParams = (key: QueryKey, path: string) => ({ path, auto: takeAsked(key) ? null : 1 })

const readContent = (sessionId: string, path: string, signal: AbortSignal) =>
  apiData<FileContent>(
    withQuery(
      `${base(sessionId)}/files/content`,
      readParams(filesKeys.content(sessionId, path), path),
    ),
    { signal, schema: fileContentSchema },
  )

/**
 * Files queries are never retried by the client's default (a 5xx is `sandbox_error`, which a retry rarely fixes and
 * which the panel offers to try again itself); a 4xx never is anyway.
 */
const dirQuery = (sessionId: string, path: string) =>
  queryOptions({
    queryKey: filesKeys.dir(sessionId, path),
    queryFn: ({ signal }) =>
      apiData<Listing>(
        withQuery(`${base(sessionId)}/files`, readParams(filesKeys.dir(sessionId, path), path)),
        { signal, schema: listingSchema },
      ),
    staleTime: tuning.LISTING_STALE_MS,
    retry: false,
    meta: { path: '/api/sessions/:id/files' },
  })

/** The workspace's top level and every open directory, in the order given (the first is the workspace). */
export const useDirectories = (sessionId: string, paths: readonly string[]) =>
  useQueries({ queries: paths.map((path) => dirQuery(sessionId, path)) })

/** One file's text and version (or why there is no text), read when it is opened. */
export const useFileContent = (sessionId: string, path: string | null) =>
  useQuery({
    queryKey: filesKeys.content(sessionId, path ?? ''),
    queryFn: ({ signal }) => readContent(sessionId, path ?? '', signal),
    enabled: path !== null,
    // The file is read again only when the panel asks (a turn ended, Refresh, a conflict): a refetch while the person
    // types must never move the version under their edit.
    staleTime: Infinity,
    refetchOnWindowFocus: false,
    retry: false,
    meta: { path: '/api/sessions/:id/files/content' },
  })

/** Read a file now, for a conflict's compare (the cache keeps it, so the editor sees the same answer). */
export const readFileNow = (client: QueryClient, sessionId: string, path: string) => {
  const queryKey = filesKeys.content(sessionId, path)
  noteAsked(queryKey)
  // The same read as `useFileContent`'s: the cache keeps this function for later invalidations, which are automatic.
  return client.fetchQuery({
    queryKey,
    queryFn: ({ signal }) => readContent(sessionId, path, signal),
    staleTime: 0,
    retry: false,
  })
}

/** `PUT …/files/content`: a mutation, so a 401 takes the app's sign-in path. Never retried (it writes). */
export const useSaveFile = (sessionId: string) =>
  useMutation({
    mutationFn: (body: SaveFile) =>
      apiData<{ version: string }>(`${base(sessionId)}/files/content`, {
        method: 'PUT',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify(body),
        schema: savedSchema,
      }),
  })

/**
 * The session's own read, polled while its sandbox is on its way up or down (`watch`), so the panel knows when to read
 * the files again. The same key as `useCodingSession`: the header's state chip follows the poll too.
 */
export const useSessionPoll = (sessionId: string, watch: boolean) =>
  useQuery({
    queryKey: codingSessionKeys.session(sessionId),
    queryFn: ({ signal }) => readCodingSession(sessionId, signal),
    refetchInterval: watch ? tuning.WAKE_POLL_MS : false,
    // A poll: its next tick is the retry.
    retry: false,
    meta: { path: '/api/sessions/:id' },
  })

/** A file's bytes as an attachment (the server sends `Content-Disposition: attachment`), for a plain link. */
export const downloadHref = (sessionId: string, path: string) =>
  apiUrl(withQuery(`${base(sessionId)}/files/download`, { path })).href
