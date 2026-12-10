/**
 * Fixtures for the session-mode tests: the server's view of a session, as `GET /api/sessions/{id}/modes` answers it
 * (`oss/server/src/sessions/modes.rs` `ModesView`), on a Claude Code session (`coding/modes/harness_modes.rs`).
 * Tests only: nothing in the app imports this file.
 */
import type { HarnessMode, ModeChoice, SessionMode, SessionModes } from './types'

/** Claude Code's modes, as the harness catalog lists them: Manual (Ask) by default. */
export const claudeCodeModes: HarnessMode[] = [
  {
    id: 'plan',
    name: 'Plan',
    description: 'Create a plan before making changes',
    level: 'plan',
    default: false,
  },
  {
    id: 'default',
    name: 'Manual',
    description: 'Always ask before making changes',
    level: 'ask',
    default: true,
  },
  {
    id: 'acceptEdits',
    name: 'Accept edits',
    description: 'Automatically accept all file edits',
    level: 'auto_edit',
    default: false,
  },
  {
    id: 'bypassPermissions',
    name: 'Bypass permissions',
    description: 'Accepts all permissions',
    level: 'auto',
    default: false,
  },
]

const ORDER: readonly SessionMode[] = ['plan', 'ask', 'auto_edit', 'auto']

/** The modes as an agent capped at `ceiling` offers them: every mode above it disabled with the server's reason. */
export const choicesUnder = (
  ceiling: SessionMode,
  modes: readonly HarnessMode[] = claudeCodeModes,
): ModeChoice[] =>
  modes.map((m) =>
    ORDER.indexOf(m.level) <= ORDER.indexOf(ceiling)
      ? { ...m, selectable: true, reason: null }
      : { ...m, selectable: false, reason: 'above_ceiling' },
  )

/** A session that never picked a mode, on an agent that allows `auto`: it runs in Claude Code's Manual. */
export const freshModes: SessionModes = {
  modes: choicesUnder('auto'),
  current_mode_id: 'default',
  desired: null,
  effective: 'ask',
  ceiling: 'auto',
  warnings: [],
}

export const modesView = (over: Partial<SessionModes> = {}): SessionModes => ({
  ...freshModes,
  ...over,
})
