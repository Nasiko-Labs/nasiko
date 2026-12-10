/**
 * Wire types for a harness session's mode: `GET /api/sessions/{id}/modes`, `GET /api/harness-agents/{id}/modes` and
 * `PUT /api/sessions/{id}/mode` (`oss/server/src/sessions/routes.rs`, `oss/server/src/sessions/modes.rs`;
 * oss/docs/HARNESS_SESSIONS.md "Session modes"), and the modes the harness catalog lists (`GET /api/harnesses`).
 * Loose objects: another edition may add fields, never remove or reshape them (API_CONVENTIONS §5). The views also carry
 * the four levels and the older shape of the harness's modes (`canonical`, `agent_modes`) for the CLI; the picker reads
 * neither.
 */
import { z } from 'zod'

/** The four Nasiko levels a harness's mode counts as, from the least an agent may do on its own to the most. */
export const SESSION_MODES = ['plan', 'ask', 'auto_edit', 'auto'] as const
export type SessionMode = (typeof SESSION_MODES)[number]

const sessionMode = z.enum(SESSION_MODES)

/**
 * One of a harness's own modes (`HarnessModeView`): its id (a pick names it as `agent:<id>`), its own name and
 * description, the Nasiko level it counts as, and whether a session that never picked one runs in it.
 */
export const harnessModeSchema = z.looseObject({
  id: z.string(),
  name: z.string(),
  description: z.string().nullish(),
  level: sessionMode,
  default: z.boolean(),
})
export type HarnessMode = z.infer<typeof harnessModeSchema>

/** One of the session's harness's modes, and whether it can be picked (`reason`: `above_ceiling`). */
const modeChoice = z.looseObject({
  ...harnessModeSchema.shape,
  selectable: z.boolean(),
  reason: z.string().nullish(),
})

export const sessionModesSchema = z.looseObject({
  /**
   * The harness's own modes, strictest first. Empty on a harness with none of its own; absent from a server older than
   * them. Either way the picker has nothing to offer.
   */
  modes: z.array(modeChoice).nullish(),
  /** The harness mode the session runs in: the pick, or the harness's default, held under the agent's ceiling. */
  current_mode_id: z.string().nullish(),
  /** What the user picked (`agent:<id>`, or a level name a CLI or A2A caller sent); null until they pick one. */
  desired: z.string().nullable(),
  /** The level Nasiko enforces: the current mode's. */
  effective: sessionMode,
  /** The highest level this agent allows: an administrator's cap, or what its approvals switch allows. */
  ceiling: sessionMode,
  warnings: z.array(z.string()),
})
export type SessionModes = z.infer<typeof sessionModesSchema>
export type ModeChoice = NonNullable<SessionModes['modes']>[number]

/** `PUT …/mode`: the pick is stored now and applies at the session's next turn. */
export const pickedSchema = z.looseObject({
  desired: z.string(),
  /** The harness mode the pick runs as. */
  mode_id: z.string().nullish(),
  effective: sessionMode,
  applies: z.literal('next_turn'),
  warnings: z.array(z.string()),
})
export type Picked = z.infer<typeof pickedSchema>
