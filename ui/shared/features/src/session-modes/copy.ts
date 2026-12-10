/**
 * Every string the session-mode picker shows (US English: `scripts/check-spelling.ts` reads this file).
 *
 * The one-line summaries say what each mode does to a coding agent's requests (oss/docs/HARNESS_SESSIONS.md
 * "Session modes"): they restate the policy table in `oss/types/src/session_mode.rs` and must move with it.
 */
import type { SessionMode } from './types'

export const MODE_COPY: Record<SessionMode, { name: string; summary: string }> = {
  plan: {
    name: 'Plan',
    summary: 'Reads and researches. Never edits, deletes or runs anything.',
  },
  ask: {
    name: 'Ask',
    summary: 'Asks before it edits, deletes, runs a command or fetches.',
  },
  auto_edit: {
    name: 'Auto-edit',
    summary:
      'Edits files in the workspace on its own. Asks before commands and anything outside it.',
  },
  auto: {
    name: 'Auto',
    summary: 'Acts on its own inside the sandbox, without asking.',
  },
}

/** Why a row cannot be picked, by the server's reason code (`oss/server/src/sessions/modes.rs`). */
const UNAVAILABLE: Record<string, string> = {
  above_ceiling: 'Above what this agent allows',
  agent_mode_not_selectable: "Can't be picked here",
}

/** What a failed pick says, by the server's error code (`ApiError` in `oss/server/src/sessions/routes.rs`). */
const PICK_FAILED: Record<string, string> = {
  mode_above_ceiling: 'This agent does not allow that mode.',
  agent_mode_not_selectable: "This agent mode can't be picked here.",
  unknown_agent_mode: 'The agent does not offer that mode (any more).',
  unknown_mode: 'That is not a session mode.',
  mode_unsupported_harness: 'This coding agent cannot be held to that mode.',
}

export const copy = {
  /** The trigger's accessible name; the visible text is the mode's own name. */
  triggerLabel: (name: string) => `Session mode: ${name}`,
  menuTitle: 'Session mode',
  /** In the menu, always: a pick is stored now and read at the session's next turn. */
  appliesNext: 'A change applies from your next message.',
  defaultTag: 'Default',
  /** The trigger's suffix while no mode has been picked: the mode in force is the session's default. */
  defaultSuffix: 'default',
  agentModes: 'Agent modes',
  agentModesHint: "The coding agent's own modes. Nasiko holds each one to the mode it counts as.",
  countsAs: (name: string) => `Counts as ${name}`,
  unavailable: (reason: string | null | undefined) =>
    (reason && UNAVAILABLE[reason]) || 'Not available',
  loading: 'Loading the session mode',
  loadFailed: "Couldn't load the session mode.",
  retry: 'Retry',
  /** After a pick, for screen readers: the trigger's text changes too, but nothing says that it was saved. */
  picked: (name: string) => `Mode set to ${name}. It applies from your next message.`,
  pickFailed: (error: { code: string | null; message: string }) =>
    `Couldn't change the mode. ${(error.code && PICK_FAILED[error.code]) || error.message}`,
  warningsLabel: 'About this mode',
}
