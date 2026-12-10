/**
 * Every string the session-mode picker shows (US English: `scripts/check-spelling.ts` reads this file). A mode's own
 * name and description are its harness's (`GET /api/sessions/{id}/modes`); the names here are Nasiko's four levels,
 * which a harness mode counts as (oss/docs/HARNESS_SESSIONS.md "Session modes").
 */
import type { SessionMode } from './types'

/** Nasiko's name for each level: the "Counts as" hint under a harness's mode, and a running turn's level. */
export const MODE_COPY: Record<SessionMode, { name: string }> = {
  plan: { name: 'Plan' },
  ask: { name: 'Ask' },
  auto_edit: { name: 'Auto-edit' },
  auto: { name: 'Auto' },
}

/** Why a row cannot be picked, by the server's reason code (`oss/server/src/sessions/modes.rs`). */
const UNAVAILABLE: Record<string, string> = {
  above_ceiling: 'Above what this agent allows',
}

/** What a failed pick says, by the server's error code (`ApiError` in `oss/server/src/sessions/routes.rs`). */
const PICK_FAILED: Record<string, string> = {
  mode_above_ceiling: 'This agent does not allow that mode.',
  unknown_agent_mode: 'The coding agent does not offer that mode.',
  unknown_mode: 'That is not a session mode.',
  mode_unsupported_harness: 'This coding agent cannot be held to that mode.',
}

export const copy = {
  /** The trigger's accessible name; the visible text is the mode's own name. */
  triggerLabel: (name: string) => `Session mode: ${name}`,
  menuTitle: 'Session mode',
  /** In the menu, always: a pick is stored now and read at the session's next turn. */
  appliesNext: 'A change applies from your next message.',
  /** On the harness's default mode, the one a session that never picked runs in. */
  defaultTag: 'Default',
  /** Under a mode: the Nasiko level it is held to. */
  countsAs: (name: string) => `Counts as ${name}`,
  unavailable: (reason: string | null | undefined) =>
    (reason && UNAVAILABLE[reason]) || 'Not available',
  loading: 'Loading the session mode',
  loadFailed: "Couldn't load the session mode.",
  retry: 'Retry',
  /** Beside the trigger while a turn runs in another mode: the pick waits for the next message. */
  nextTurn: (picked: string, running: string) =>
    `${picked} from your next message. This turn stays in ${running}.`,
  /** After a pick, for screen readers: the trigger's text changes too, but nothing says that it was saved. */
  picked: (name: string) => `Mode set to ${name}. It applies from your next message.`,
  pickFailed: (error: { code: string | null; message: string }) =>
    `Couldn't change the mode. ${(error.code && PICK_FAILED[error.code]) || error.message}`,
  warningsLabel: 'About this mode',
}
