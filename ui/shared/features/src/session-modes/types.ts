/**
 * Wire types for a harness session's mode: `GET /api/sessions/{id}/modes` and `PUT /api/sessions/{id}/mode`
 * (`oss/server/src/sessions/routes.rs`, `oss/server/src/sessions/modes.rs`; oss/docs/HARNESS_SESSIONS.md "Session modes").
 * Loose objects: the enterprise edition may add fields, never remove or reshape them (API_CONVENTIONS §5).
 */
import { z } from 'zod'

/** The four modes, from the least an agent may do on its own to the most. */
export const SESSION_MODES = ['plan', 'ask', 'auto_edit', 'auto'] as const
export type SessionMode = (typeof SESSION_MODES)[number]

const sessionMode = z.enum(SESSION_MODES)

/** One of the four Nasiko modes, and whether it can be picked (`reason`: `above_ceiling`). */
const canonicalChoice = z.looseObject({
  mode: sessionMode,
  enabled: z.boolean(),
  reason: z.string().nullish(),
})

/**
 * One of the agent's own modes. `counts_as` is the Nasiko mode it is held to; `reason` says why it cannot be picked
 * (`agent_mode_not_selectable`, `above_ceiling`).
 */
const agentModeChoice = z.looseObject({
  id: z.string(),
  name: z.string(),
  description: z.string().nullish(),
  selectable: z.boolean(),
  counts_as: sessionMode,
  reason: z.string().nullish(),
})

export const sessionModesSchema = z.looseObject({
  /** What the user picked (`plan`…`auto`, or `agent:<id>`); null until they pick one. */
  desired: z.string().nullable(),
  /** What Nasiko enforces: the pick held under the cap, or with none the agent's default mode (never `auto`). */
  effective: sessionMode,
  /** The highest mode an administrator allows on this agent. */
  ceiling: sessionMode,
  canonical: z.array(canonicalChoice),
  /** The agent's own modes as it last advertised them; empty until a turn has opened the session. */
  agent_modes: z.array(agentModeChoice),
  current_agent_mode_id: z.string().nullable(),
  warnings: z.array(z.string()),
})
export type SessionModes = z.infer<typeof sessionModesSchema>
export type CanonicalChoice = SessionModes['canonical'][number]
export type AgentModeChoice = SessionModes['agent_modes'][number]

/** `PUT …/mode`: the pick is stored now and applies at the session's next turn. */
export const pickedSchema = z.looseObject({
  desired: z.string(),
  effective: sessionMode,
  applies: z.literal('next_turn'),
  warnings: z.array(z.string()),
})
export type Picked = z.infer<typeof pickedSchema>
