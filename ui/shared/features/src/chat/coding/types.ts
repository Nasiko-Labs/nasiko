/**
 * Coding sessions' wire types, from nasiko-cloud-rs eadcdae1c `oss/server/src/sessions/routes.rs` (`HarnessView`,
 * `SessionView`, `CreateSession`, `ListParams`; oss/docs/HARNESS_SESSIONS.md §4): `GET /api/harnesses`,
 * `GET /api/sessions`, `POST /api/sessions` and `GET /api/sessions/{id}`; `POST /api/sessions/{id}/suspend` and
 * `DELETE /api/sessions/{id}` answer no view (`coding/actions.ts`). Successes are `{data}` envelopes (the lists'
 * add `has_more` and cursors; the catalog is always one page), failures `{error, code}`. Loose objects: a server may add fields, never remove or reshape them
 * (API_CONVENTIONS §5).
 */
import { z } from 'zod'
import { harnessModeSchema } from '@nasiko/features/session-modes/types'

/** A harness a session can be opened on. The catalog lists only enabled ones, none while sessions are off or not set up. */
export const harnessSchema = z.looseObject({
  /** `codex`, `claude-code`, `opencode`: what `POST /api/sessions` takes as `harness`. */
  id: z.string(),
  /** Its display name ("Codex"). */
  name: z.string(),
  image: z.string(),
  protocol_version: z.number(),
  enabled: z.boolean(),
  /**
   * Its own modes, strictest first, the default flagged (`HarnessView.modes`): what a first session can be opened in,
   * before the person's harness agent exists to ask. Absent from a server older than them.
   */
  modes: z.array(harnessModeSchema).nullish(),
})
export type Harness = z.infer<typeof harnessSchema>

export const harnessesSchema = z.array(harnessSchema)

/** `chat_sessions.runtime_state` of a coding session: its sandbox's lifecycle (§2). */
export const RUNTIME_STATES = ['parked', 'starting', 'running', 'stopping'] as const
export type RuntimeState = (typeof RUNTIME_STATES)[number]

/**
 * A slash command the session's harness offers (ACP `available_commands_update`), as the composer's "/" menu lists it:
 * `/name`, what it does, and what to type after it (`hint`), when the harness says.
 */
export const availableCommandSchema = z.looseObject({
  name: z.string(),
  description: z.string(),
  hint: z.string().nullish(),
})
export type AvailableCommand = z.infer<typeof availableCommandSchema>

/**
 * One subagent of a running background phase, as `GET /api/sessions/{id}` names it (from the launching reply's
 * snapshot): `state` is ACP's (`running`, `requires_action`, `idle`). `model` is read as a name or as the snapshot's
 * `{id, name}`: the contract names the field, not its shape.
 */
export const backgroundSubagentSchema = z.looseObject({
  id: z.string().min(1),
  /** The subagent that started it; null for the root's own. */
  parent_id: z.string().nullish(),
  title: z.string().nullish(),
  agent_type: z.string().nullish(),
  model: z
    .union([z.string(), z.looseObject({ id: z.string().nullish(), name: z.string().nullish() })])
    .nullish()
    .catch(null),
  state: z.string().nullish(),
  started_at: z.string().nullish(),
  ended_at: z.string().nullish(),
})
export type BackgroundSubagent = z.infer<typeof backgroundSubagentSchema>

/**
 * One command an agent left running, as `GET /api/sessions/{id}` names it (the `task` event's fields): `state` is
 * `running`, `completed`, `failed`, `stopped` or `lost`, read as a plain string.
 */
export const backgroundTaskSchema = z.looseObject({
  id: z.string().min(1),
  kind: z.string().nullish(),
  name: z.string().nullish(),
  description: z.string().nullish(),
  state: z.string().nullish(),
  tool_call_id: z.string().nullish(),
  /** The subagent that started it; null for the root's own. */
  parent_id: z.string().nullish(),
  started_at: z.string().nullish(),
  ended_at: z.string().nullish(),
})
export type BackgroundTaskRow = z.infer<typeof backgroundTaskSchema>

/** Each row read on its own: one this build cannot read drops alone. */
const rowsOf = <T extends z.ZodType>(schema: T) =>
  z
    .array(z.unknown())
    .nullish()
    .transform((rows) =>
      (rows ?? []).flatMap((row) => {
        const read = schema.safeParse(row)
        return read.success ? [read.data as z.infer<T>] : []
      }),
    )

/**
 * A harness turn's background phase while it runs (the session's `bg:` lease): its A2A task (`tasks/resubscribe`,
 * `tasks/cancel`), since when, its subagents and the commands left running. Each row is read on its own, so one this
 * build cannot read drops alone. An older server sends no `tasks`.
 */
export const sessionBackgroundSchema = z.looseObject({
  task_id: z.string().min(1),
  since: z.string().nullish(),
  subagents: rowsOf(backgroundSubagentSchema),
  tasks: rowsOf(backgroundTaskSchema),
})
export type SessionBackground = z.infer<typeof sessionBackgroundSchema>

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
  /** The mode the user picked (`agent:<id>`, or a level name a CLI or A2A caller sent); null until they pick one. */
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
  /**
   * The slash commands its harness offers, empty until the harness has sent its list (before the session's first turn).
   * An older server sends none: read it through `sessionCommands`, which takes absent as empty.
   */
  available_commands: z.array(availableCommandSchema).nullish(),
  /**
   * How the session's last turn ended (`completed`, `failed`, `canceled`; coding/lifecycle.rs `TurnOutcome`), null before
   * its first. A string, not the enum, as `runtime_state` is; an older server sends none.
   */
  last_turn_state: z.string().nullish(),
  /**
   * Why the last background start (an open or a wake) failed: `session_limit`, `session_busy`, `not_configured` or
   * `start_failed`; null once the next start or turn begins. A string, not the enum; an older server sends none.
   */
  last_start_error: z.string().nullish(),
  /**
   * The background phase running now: a turn's subagents still at work after its answer (`bg:` lease), null while
   * none runs. An older server sends none; an unreadable one reads as none rather than failing the session's read.
   */
  background: sessionBackgroundSchema.nullish().catch(null),
})
export type CodingSession = z.infer<typeof codingSessionSchema>

/**
 * `GET /api/sessions/{id}/subagents/{subagent_id}/transcript` (sessions/routes/transcript.rs, `sessions/transcript/
 * entries.rs`): who spoke, what they said, and the calls the subagent made with what came back, masked and cut.
 */
const transcriptCallSchema = z.looseObject({
  name: z.string(),
  input_summary: z.string().nullish(),
  output_summary: z.string().nullish(),
  /** `completed`, `failed` or `pending` (not answered when it was read). */
  status: z.string().nullish(),
})
const transcriptEntrySchema = z.looseObject({
  /** `user` (what was sent to it: its task, a later message) or `assistant` (the subagent). */
  role: z.string(),
  text: z.string().nullish(),
  tool_calls: z.array(transcriptCallSchema).nullish(),
})
export const subagentTranscriptSchema = z.looseObject({
  harness: z.string().nullish(),
  subagent_id: z.string(),
  entries: z.array(transcriptEntrySchema),
  /** Past the server's budget nothing more was taken. */
  truncated: z.boolean().nullish(),
})
export type SubagentTranscript = z.infer<typeof subagentTranscriptSchema>
export type TranscriptEntry = z.infer<typeof transcriptEntrySchema>

/** `POST /api/sessions/{id}/wake`: the session's sandbox state after the wake, and the turn running there, if any. */
export const wokenSchema = z.looseObject({
  runtime_state: z.string(),
  running_turn_id: z.string().nullish(),
})
export type Woken = z.infer<typeof wokenSchema>

/** `GET /api/sessions/{id}/ports` (`sessions/routes/preview.rs`): the ports listening in the session's sandbox. */
export const listeningPortsSchema = z.looseObject({
  ports: z.array(z.looseObject({ port: z.number(), address: z.string() })),
})
export type ListeningPorts = z.infer<typeof listeningPortsSchema>

const NO_COMMANDS: readonly AvailableCommand[] = []

/** The session's slash commands: none while the harness hasn't listed them, or from a server that sends none. */
export const sessionCommands = (
  s: Pick<CodingSession, 'available_commands'> | undefined,
): readonly AvailableCommand[] => s?.available_commands ?? NO_COMMANDS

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
 * `POST /api/sessions` (`CreateSession`). A blank `repo` means none. `mode` (one of the harness's modes, always sent as
 * `agent:<id>`: a bare name is read as a level first) opens the session in it, checked against the caller's harness
 * agent before anything is written (`400 unknown_mode`, `unknown_agent_mode`, `mode_unsupported_harness`, `403
 * mode_above_ceiling`); absent, the session runs in its harness's default mode until a pick.
 */
export interface OpenCodingSession {
  harness: string
  repo?: string
  mode?: string
}
