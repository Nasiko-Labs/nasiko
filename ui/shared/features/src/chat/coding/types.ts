/**
 * Coding sessions' wire types, from nasiko-cloud-rs eadcdae1c `oss/server/src/sessions/routes.rs` (`HarnessView`,
 * `SessionView`, `CreateSession`, `ListParams`; oss/docs/HARNESS_SESSIONS.md §4): `GET /api/harnesses`,
 * `GET /api/sessions`, `POST /api/sessions` and `GET /api/sessions/{id}`; `POST /api/sessions/{id}/suspend` and
 * `DELETE /api/sessions/{id}` answer no view (`coding/actions.ts`). Successes are `{data}` envelopes (the lists'
 * add `has_more` and cursors; the catalog is always one page), failures `{error, code}`. Loose objects: a server may add fields, never remove or reshape them
 * (API_CONVENTIONS §5).
 */
import { z } from 'zod'

/** A harness a session can be opened on. The catalog lists only enabled ones, none while sessions are off or not set up. */
export const harnessSchema = z.looseObject({
  /** `codex`, `claude-code`, `opencode`: what `POST /api/sessions` takes as `harness`. */
  id: z.string(),
  /** Its display name ("Codex"). */
  name: z.string(),
  image: z.string(),
  protocol_version: z.number(),
  enabled: z.boolean(),
})
export type Harness = z.infer<typeof harnessSchema>

export const harnessesSchema = z.array(harnessSchema)

/** `chat_sessions.runtime_state` of a coding session: its sandbox's lifecycle (§2). */
export const RUNTIME_STATES = ['parked', 'starting', 'running', 'stopping'] as const
export type RuntimeState = (typeof RUNTIME_STATES)[number]

/**
 * One coding session, the caller's own (someone else's is a 404 `session_not_found`). `session_id` is also the
 * chat's id and the A2A `contextId` its turns are sent under; `agent_id` is the user's harness agent the first message
 * goes to. `runtime_state` is a string, not the enum: the server writes the column and a newer one may add a state.
 */
export const codingSessionSchema = z.looseObject({
  session_id: z.string(),
  /** The harness id; null only for a session whose agent lost its harness. */
  harness: z.string().nullable(),
  agent_id: z.string().nullable(),
  /** `parked`, `starting`, `running` or `stopping` (`RUNTIME_STATES`); an open answers `starting` or `running`. */
  runtime_state: z.string(),
  sandbox_ref: z.string().nullable(),
  last_turn_at: z.string().nullable(),
  suspended_at: z.string().nullable(),
  /** The repository cloned into `/workspace`, as given (trimmed). */
  workspace_repo: z.string().nullable(),
  /** The mode the user picked (`plan`, `ask`, `auto_edit`, `auto`, `agent:<id>`); null until they pick one. */
  desired_mode: z.string().nullable(),
  /** The A2A task id of the turn running now (for `tasks/resubscribe`, `tasks/cancel`); null while none runs. */
  running_turn_id: z.string().nullable(),
  /** The session's chat title: "Coding session" until its first message names it. Absent on an older server. */
  title: z.string().nullish(),
  /**
   * When the session was opened (the list sorts by `COALESCE(last_turn_at, created_at)`). The server sends it on every
   * view (`GET /api/sessions`, `GET /api/sessions/{id}`, `POST /api/sessions`); one from before it did (eadcdae1c)
   * didn't, so its absence is tolerated: such a session with no turn yet has no time to show.
   */
  created_at: z.string().nullish(),
})
export type CodingSession = z.infer<typeof codingSessionSchema>

/** `GET /api/sessions`: the caller's own sessions, newest activity first, a page at a time (`next_cursor`). */
export const codingSessionsPageSchema = z.looseObject({
  data: z.array(codingSessionSchema),
  has_more: z.boolean(),
  next_cursor: z.string().nullable(),
})
export interface CodingSessionsPage {
  data: CodingSession[]
  has_more: boolean
  next_cursor: string | null
  prev_cursor?: string | null
}

/**
 * `POST /api/sessions` (`CreateSession`). A blank `repo` means none. `mode` (`plan`, `ask`, `auto_edit`, `auto`) opens
 * the session in it, checked against the caller's harness agent before anything is written (`400 unknown_mode`,
 * `403 mode_above_ceiling`); absent, the session runs in the default mode until a pick.
 */
export interface OpenCodingSession {
  harness: string
  repo?: string
  mode?: string
}
