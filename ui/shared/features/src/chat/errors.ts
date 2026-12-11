/**
 * One error shape for every Chat failure (plan §6.6, DX-E1). `certainty` drives recovery:
 * - `not-dispatched`: nothing reached the agent (create or user-row save failed).
 * - `rejected-before-run`: the server refused the turn before running it (400/403/404/429/503).
 * - `unknown`: the request was sent; the agent may have run (5xx, network, stream drop).
 * Only `unknown` asks before "Run again" (DS13).
 */
import { ApiError, serverMessageOf } from '@nasiko/data-access/client'
import type { ChatRefusal, Slots } from '@nasiko/app-core/edition/edition'
import type { RepoProblem } from './coding/repo'
import type { CodingFailure } from './codingEvents'
import { copy, errorCopy, type ErrorCopy, type ErrorKey } from './copy'
import type { HarnessName } from './identity'

export type ChatErrorPhase =
  'create' | 'save-user' | 'upload' | 'dispatch' | 'stream' | 'save-assistant'
export type Certainty = 'not-dispatched' | 'rejected-before-run' | 'unknown' | 'definite'

export class ChatError extends Error {
  readonly phase: ChatErrorPhase
  readonly key: ErrorKey
  readonly certainty: Certainty
  readonly status?: number
  readonly rpcCode?: number
  readonly serverDetail?: string
  /**
   * Whether sending the message again may work, when the server said (a coding turn's `error` event, or its refusal):
   * `false` offers no Run again or Retry. Unset everywhere else, where `certainty` alone decides.
   */
  readonly retryable?: boolean
  constructor(init: {
    phase: ChatErrorPhase
    key: ErrorKey
    certainty: Certainty
    status?: number
    rpcCode?: number
    serverDetail?: string
    retryable?: boolean
  }) {
    super(init.key)
    this.name = 'ChatError'
    this.phase = init.phase
    this.key = init.key
    this.certainty = init.certainty
    this.status = init.status
    this.rpcCode = init.rpcCode
    this.serverDetail = init.serverDetail
    this.retryable = init.retryable
  }
}

/** JSON-RPC error body `{error:{code,message}}`, when the server sent one. */
function rpcError(body: unknown): { code?: number; message?: string } {
  if (body && typeof body === 'object' && 'error' in body) {
    const e = (body as { error: unknown }).error
    if (e && typeof e === 'object')
      return {
        code:
          typeof (e as { code?: unknown }).code === 'number'
            ? (e as { code: number }).code
            : undefined,
        message:
          typeof (e as { message?: unknown }).message === 'string'
            ? (e as { message: string }).message
            : undefined,
      }
    if (typeof e === 'string') return { message: e }
  }
  return {}
}

/** Which request failed: routed chats, reconnects and coding sessions get their own copy (v1b §5.6). */
export interface DispatchContext {
  chatMode: 'direct' | 'routed'
  operation: 'send' | 'rerun' | 'resume' | 'reattach'
  /** A coding session's turn (the user's own harness agent): its refusals are the session's, never an agent's. */
  coding?: boolean
}

/**
 * Map a failed dispatch response (before any frame) to a ChatError. HTTP status decides; a
 * JSON-RPC body, when it parses, only adds its code and message (R1). A plain-text body (429)
 * is kept as the server detail.
 */
export function dispatchError(
  status: number,
  body: unknown,
  ctx: DispatchContext = { chatMode: 'direct', operation: 'send' },
): ChatError {
  const rpc = rpcError(body)
  const detail = rpc.message ?? serverMessageOf(body) ?? undefined
  const base = { phase: 'dispatch' as const, status, rpcCode: rpc.code, serverDetail: detail }
  if (ctx.chatMode === 'routed')
    return routedDispatchError(status, base, ctx.operation === 'resume')
  const coding = codingRefusal(status, rpc.code, ctx.coding ? { reason: detail } : null)
  if (coding)
    // The words say all the server did, so its message stays out of the notice (status and code stay in Details),
    // except a refusal to run as the server is set up: its reason says what to change.
    return new ChatError({
      ...base,
      serverDetail: coding.key === 'codingNotConfigured' ? detail : undefined,
      key: coding.key,
      certainty: 'rejected-before-run',
      retryable: coding.retryable,
    })
  if (status === 400)
    return new ChatError({ ...base, key: 'badRequest', certainty: 'rejected-before-run' })
  if (status === 403)
    return new ChatError({ ...base, key: 'forbidden', certainty: 'rejected-before-run' })
  if (status === 404)
    return new ChatError({ ...base, key: 'agentGone', certainty: 'rejected-before-run' })
  // The agent, not Open Runtime, refused the body (a2a_dispatch.rs's `AgentRejected`); it never
  // ran, so this is one of the few failures the user can fix outright by dropping the file.
  if (status === 413)
    return new ChatError({ ...base, key: 'messageTooLarge', certainty: 'rejected-before-run' })
  // quirk: §10.11 — 429 has no Retry-After, so the copy says "a minute".
  if (status === 429)
    return new ChatError({ ...base, key: 'rateLimited', certainty: 'rejected-before-run' })
  // A 503 is "the agent isn't running" only when the server says so (or says nothing): the same status also
  // carries refusals such as an unreadable attachment, whose reason the notice shows.
  if (status === 503)
    return new ChatError({
      ...base,
      key: agentNotRunning(rpc.code, detail) ? 'noAgents' : 'refusedWithReason',
      certainty: 'rejected-before-run',
    })
  // A 5xx with a reason is the server's answer, not a dropped connection. Its catch-all text names no reason.
  if (status >= 500 && detail && !GENERIC_SERVER_TEXT.test(detail))
    return new ChatError({ ...base, key: 'serverError', certainty: 'unknown' })
  return new ChatError({ ...base, key: 'cutOff', certainty: 'unknown' })
}

/** The server's catch-all 500 text (a2a_dispatch.rs `Internal`): it names no cause. */
const GENERIC_SERVER_TEXT = /^internal (server )?error\.?$/i

/** JSON-RPC code of a target-resolution failure (a2a_dispatch.rs `Resolve`: not running, parked, workload down). */
const RPC_RESOLVE = -32609
/** A coding session already has a turn running (a2a_dispatch.rs `SessionBusy`, HTTP 409). */
const RPC_SESSION_BUSY = -32608
/** The session admission refused the turn (sessions/admission.rs `SESSION_REFUSED`): sessions are off, HTTP 403. */
const RPC_SESSION_REFUSED = -32610
/** Every running session of the user's harness agent is in use (sessions/room.rs `SESSION_LIMIT_RPC_CODE`, HTTP 409). */
const RPC_SESSION_LIMIT = -32611
/** A coding session that isn't the caller's, or no longer exists (a2a_dispatch.rs `SessionNotFound`, HTTP 404). */
const RPC_SESSION_NOT_FOUND = -32607
/** a2a_dispatch.rs `Unavailable`, HTTP 503: for a harness turn, the server can't run it as set up (`NotConfigured`). */
const RPC_UNAVAILABLE = -32603

const agentNotRunning = (rpcCode: number | undefined, detail: string | undefined) =>
  !detail || rpcCode === RPC_RESOLVE || /no agents available/i.test(detail)

/**
 * A coding turn the server refused before it ran, by its status and JSON-RPC code; null for anything else. `session`:
 * the turn is a coding session's (else only the codes no other chat gets count), with the refusal's reason.
 */
function codingRefusal(
  status: number,
  rpcCode: number | undefined,
  session: { reason?: string } | null,
): { key: ErrorKey; retryable: boolean } | null {
  if (status === 409 && rpcCode === RPC_SESSION_BUSY)
    return { key: 'codingTurnRunning', retryable: true }
  if (status === 409 && rpcCode === RPC_SESSION_LIMIT)
    return { key: 'codingSessionLimit', retryable: true }
  if (status === 403 && rpcCode === RPC_SESSION_REFUSED)
    return { key: 'codingSessionsOff', retryable: false }
  if (!session) return null
  if (status === 404 && rpcCode === RPC_SESSION_NOT_FOUND)
    return { key: 'codingSessionGone', retryable: false }
  // `harness_agent_stream`'s `NotConfigured`: the reason says what to change, so sending again can't work until then.
  if (status === 503 && rpcCode === RPC_UNAVAILABLE && session.reason)
    return { key: 'codingNotConfigured', retryable: false }
  return null
}

function routedDispatchError(
  status: number,
  base: { phase: 'dispatch'; status: number; rpcCode?: number; serverDetail?: string },
  resume: boolean,
): ChatError {
  const refused = (key: ErrorKey) =>
    new ChatError({ ...base, key, certainty: 'rejected-before-run' })
  if (resume) {
    // A reconnect never re-runs anything: the continuation already ran server-side (§2.7).
    if (status === 403) return refused('routedReconnectForbidden')
    if (status === 429) return refused('routedRateLimited')
    return new ChatError({ ...base, key: 'routedMayStillArrive', certainty: 'unknown' })
  }
  if (status === 400) return refused('routedBadRequest')
  if (status === 403) return refused('routedForbidden')
  if (status === 429) return refused('routedRateLimited')
  if (status === 503 || status === 404) return refused('routedNoAgents')
  return new ChatError({ ...base, key: 'routedInternal', certainty: 'unknown' })
}

/** Map an ApiError (or network failure) from a REST call to a ChatError for that phase. */
export function restError(phase: ChatErrorPhase, err: unknown): ChatError {
  const status = err instanceof ApiError ? err.status : undefined
  const detail = err instanceof ApiError ? (err.serverMessage ?? undefined) : undefined
  if (phase === 'create')
    return new ChatError({
      phase,
      key: status === 403 ? 'forbidden' : 'createFailed',
      certainty: 'not-dispatched',
      status,
      serverDetail: detail,
    })
  if (phase === 'save-user')
    return new ChatError({
      phase,
      key: 'saveUserFailed',
      certainty: 'not-dispatched',
      status,
      serverDetail: detail,
    })
  // The upload runs before anything is dispatched, so a failure here reached no agent either.
  if (phase === 'upload')
    return new ChatError({
      phase,
      key: 'uploadFailed',
      certainty: 'not-dispatched',
      status,
      serverDetail: detail,
    })
  if (phase === 'save-assistant') {
    // 4xx: the server refused the row, so it is definitely not saved. Anything else may have committed.
    const definite = status !== undefined && status >= 400 && status < 500 && status !== 408
    return new ChatError({
      phase,
      key: definite ? 'saveDefinite' : 'saveUnknown',
      certainty: definite ? 'definite' : 'unknown',
      status,
      serverDetail: detail,
    })
  }
  return new ChatError({ phase, key: 'cutOff', certainty: 'unknown', status, serverDetail: detail })
}

/** A turn the agent or the orchestrator ended as failed, with its failure text exactly as sent. */
export const failedTurnError = (
  key: 'agentFailed' | 'routedFailed',
  detail: string | undefined,
): ChatError => new ChatError({ phase: 'stream', key, certainty: 'unknown', serverDetail: detail })

/** A coding turn's `error` codes that never let the turn run (HARNESS_SESSIONS.md §3), and their words. */
const NOT_STARTED: Record<string, ErrorKey> = {
  session_limit: 'codingSessionLimit',
  session_busy: 'codingSessionBusy',
  not_configured: 'codingNotConfigured',
  start_failed: 'codingStartFailed',
}

/**
 * A turn the agent ended as failed. A coding turn's `error` event (`failure`) says why: a turn that never started gets
 * its own words (only `not_configured` keeps the server's text, which says what to change), any other failure is the
 * agent's, with its message; either offers Run again only when the server said it may work. Without one, the agent's
 * failure text exactly as sent.
 */
export function turnFailure(failure: CodingFailure | null, message: string | undefined): ChatError {
  if (!failure) return failedTurnError('agentFailed', message)
  const key = NOT_STARTED[failure.code]
  if (!key)
    return new ChatError({
      phase: 'stream',
      key: 'agentFailed',
      certainty: 'unknown',
      serverDetail: failure.message || message,
      retryable: failure.retryable,
    })
  return new ChatError({
    phase: 'stream',
    key,
    certainty: 'rejected-before-run',
    serverDetail: key === 'codingNotConfigured' ? failure.message || message : undefined,
    retryable: failure.retryable,
  })
}

/** Coding sessions are turned off on this server: Send stays off until the page loads again. */
export const sessionsOff = (error: unknown): boolean =>
  error instanceof ChatError && error.key === 'codingSessionsOff'

/** An error's words. A coding session's words name its harness (`harness`, its display name; "coding" when unknown). */
export function errorWords(error: Pick<ChatError, 'key'>, harness?: string): ErrorCopy {
  const c: ErrorCopy = errorCopy[error.key]
  return error.key === 'codingSessionLimit' && harness
    ? { ...c, problem: copy.sessionsAllBusy(harness) }
    : c
}

/**
 * The layer's words for a failure it recognises as a refusal (the `chatRefusal` slot), else null: a turn that ended as
 * failed, or a 503 whose words say why the agent couldn't take the turn.
 */
export function refusalOf(error: ChatError, read: Slots['chatRefusal']): ChatRefusal | null {
  if (!read || !error.serverDetail) return null
  if (
    error.key !== 'agentFailed' &&
    error.key !== 'routedFailed' &&
    error.key !== 'noAgents' &&
    error.key !== 'refusedWithReason'
  )
    return null
  return read(error.serverDetail)
}

/**
 * A saved row's failure (`metadata.turn_error`, written when a turn ended as failed), as the same
 * error the live turn showed, or null for an ordinary reply.
 */
export function savedTurnError(metadata: unknown): ChatError | null {
  const e =
    metadata && typeof metadata === 'object'
      ? (metadata as { turn_error?: unknown }).turn_error
      : undefined
  if (!e || typeof e !== 'object') return null
  const { message, source } = e as { message?: unknown; source?: unknown }
  return failedTurnError(
    source === 'orchestrator' ? 'routedFailed' : 'agentFailed',
    typeof message === 'string' ? message : undefined,
  )
}

/**
 * A coding turn's failure as the server saved it (`metadata.coding_agent.turn_error = {message}`): on an assistant row
 * with no text when nothing else was worth saving, or on the turn's reply. The same error the live turn showed (an
 * agent failure, with its message), or null.
 */
export function savedCodingTurnError(metadata: unknown): ChatError | null {
  const coding =
    metadata && typeof metadata === 'object'
      ? (metadata as { coding_agent?: unknown }).coding_agent
      : undefined
  const e =
    coding && typeof coding === 'object'
      ? (coding as { turn_error?: unknown }).turn_error
      : undefined
  if (!e || typeof e !== 'object') return null
  const { message } = e as { message?: unknown }
  return failedTurnError('agentFailed', typeof message === 'string' ? message : undefined)
}

/** Whether "Run again" must ask first. */
export const needsRunAgainConfirm = (e: ChatError | null | undefined) =>
  !e || e.certainty === 'unknown'

/** A failure before any turn exists, as one line: the notice under the composer and the announcement. */
export const sendErrorText = (error: unknown): string | null => {
  if (!error) return null
  const c = errorCopy[error instanceof ChatError ? error.key : 'createFailed']
  const said =
    error instanceof ChatError
      ? error.serverDetail
      : error instanceof ApiError
        ? (error.serverMessage ?? undefined)
        : undefined
  return said
    ? `${c.problem} ${copy.serverSaid(asSentence(said))} ${c.action}`
    : `${c.problem} ${c.action}`
}

/** The server's reason as a sentence, so the line's next sentence doesn't run into it. */
export const asSentence = (t: string) => (/[.!?]$/.test(t) ? t : `${t}.`)

// ── Opening a coding session (`POST /api/sessions`) ─────────────────────────────────────────────────────────────────
// The codes are nasiko-cloud-rs eadcdae1c `oss/server/src/sessions/routes.rs` (`create_session`, `valid_repo`,
// `enabled_harness`, `own_harness_agent`) and `sessions/admission.rs` (`SessionRefusal::sessions_disabled`); an
// edition's admission answers with its own refusal (EE: an upload's `402`, the shared `{error, code, actions?}` body),
// shown in the server's words as the deploy form shows the same refusal.

export type OpenSessionFailureKey =
  | 'invalidRepo'
  | 'modeUnknown'
  | 'modeAboveCeiling'
  | 'modeUnsupported'
  | 'modeNotOffered'
  | 'unknownHarness'
  | 'sessionsDisabled'
  | 'notReady'
  | 'agentNameTaken'
  | 'agentDeleted'
  | 'refused'
  | 'failed'

export interface OpenSessionFailure {
  key: OpenSessionFailureKey
  /** One line for the person. */
  text: string
  /** Sending the same request again may work. */
  retryable: boolean
  /**
   * The form field the text belongs under (`repo`: the repository field; `mode`: the mode pick), else the form as a
   * whole.
   */
  field: 'repo' | 'mode' | null
  /** The harness is gone from the catalog: read it again (`codingSessionKeys.harnesses`). */
  refetchHarnesses: boolean
  /**
   * No clear answer: no response or a deadline (`status` null), the network down (apiFetch's 502), or the server or a
   * gateway failing (any 5xx it didn't word as a refusal). The session may have been opened all the same, so look for
   * it before trying again.
   */
  unclear: boolean
  /** The response's status; null when no response came (network, deadline). A 401 is the app's sign-in path. */
  status: number | null
}

/**
 * A plan refusal (paying or a plan change resolves it): a 402, or a 403 or 409 that lists next steps, the rule
 * `app-core/paymentRequired.ts` records them by.
 */
const isPlanRefusal = (err: ApiError) =>
  err.status === 402 ||
  ((err.status === 403 || err.status === 409) &&
    !!err.body &&
    typeof err.body === 'object' &&
    Array.isArray((err.body as { actions?: unknown }).actions))

/**
 * A refused or failed `POST /api/sessions`, in words (pure). `harness` is the harness the person picked, by its id and
 * display name. A code the UI doesn't know, a 5xx or no answer at all reads as "Couldn't start the session." and may be
 * tried again.
 */
export function openSessionFailure(err: unknown, harness: HarnessName): OpenSessionFailure {
  const t = copy.openSession
  const status = err instanceof ApiError ? err.status : null
  const out = (
    key: OpenSessionFailureKey,
    text: string,
    more: Partial<Pick<OpenSessionFailure, 'retryable' | 'field' | 'refetchHarnesses'>> = {},
  ): OpenSessionFailure => ({
    key,
    text,
    retryable: false,
    field: null,
    refetchHarnesses: false,
    unclear: false,
    status,
    ...more,
  })
  // No word from the server itself, or its own failure: it may have opened the session before the answer was lost.
  const unclear = (): OpenSessionFailure => ({
    ...out('failed', t.failed, { retryable: true }),
    unclear: status === null || status >= 500,
  })
  if (!(err instanceof ApiError)) return unclear()
  switch (`${err.status} ${err.code ?? ''}`) {
    case '400 invalid_repo':
      return out('invalidRepo', err.serverMessage ?? t.failed, { field: 'repo' })
    // The picked mode, checked against the caller's harness agent (or one as it will be created) before anything is
    // written (routes.rs `open_mode`, `ModeError`): nothing was opened, and another pick may pass.
    case '400 unknown_mode':
      return out('modeUnknown', t.modeUnknown, { field: 'mode' })
    case '403 mode_above_ceiling':
      return out('modeAboveCeiling', t.modeAboveCeiling, { field: 'mode' })
    case '400 mode_unsupported_harness':
      return out('modeUnsupported', t.modeUnsupported(harness.name), { field: 'mode' })
    case '400 unknown_agent_mode':
      return out('modeNotOffered', t.modeNotOffered(harness.name), { field: 'mode' })
    case '400 unknown_harness':
      return out('unknownHarness', t.unknownHarness(harness.name), { refetchHarnesses: true })
    case '403 harness_sessions_disabled':
      return out('sessionsDisabled', t.disabled)
    case '503 harness_not_ready':
      return out('notReady', t.notReady)
    case '409 harness_agent_name_taken':
      return out('agentNameTaken', t.nameTaken(harness.id, harness.name))
    case '409 harness_agent_deleted':
      return out('agentDeleted', t.agentDeleted(harness.name), { retryable: true })
  }
  if (isPlanRefusal(err) && err.serverMessage) return out('refused', err.serverMessage)
  return unclear()
}

/** A repository the check refused, in words (`coding/repo.ts` `repoProblem`); a scp-like one also offers its ssh URL. */
export function repoProblemText(problem: RepoProblem): string {
  const t = copy.repo
  switch (problem.kind) {
    case 'tooLong':
      return t.tooLong
    case 'notUrl':
      return t.notUrl
    case 'scpLike':
      return t.scpLike
    case 'scheme':
      return t.scheme
    case 'credentials':
      return t.credentials
  }
}

/** A refused suspend or delete of a coding session, in words (pure). */
export interface SessionActionFailure {
  /** 404 `session_not_found`: deleted elsewhere (another tab, the CLI), or never the caller's. Its row goes. */
  gone: boolean
  text: string
}

const notFound = (err: unknown) => err instanceof ApiError && err.status === 404

/**
 * `POST /api/sessions/{id}/suspend` refused (HARNESS_SESSIONS.md §4): `409 session_busy` while a turn uses the session;
 * `502 sandbox_error` (the sandbox provider failed), a 5xx, no answer or anything else may pass on a later try.
 */
export function suspendSessionFailure(err: unknown): SessionActionFailure {
  const t = copy.sessionActions
  if (notFound(err)) return { gone: true, text: t.gone }
  if (err instanceof ApiError && err.status === 409) return { gone: false, text: t.suspendBusy }
  return { gone: false, text: t.suspendFailed }
}

/**
 * `DELETE /api/sessions/{id}` refused: `409 session_busy` while a turn (or a suspend) holds the session, since a running
 * turn is never killed; anything else may pass on a later try.
 */
export function deleteSessionFailure(err: unknown): SessionActionFailure {
  const t = copy.sessionActions
  if (notFound(err)) return { gone: true, text: t.gone }
  if (err instanceof ApiError && err.status === 409) return { gone: false, text: t.deleteBusy }
  return { gone: false, text: t.deleteFailed }
}
