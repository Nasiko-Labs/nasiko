/**
 * Fixtures for the session-mode tests: the server's view of a session, as `GET /api/sessions/{id}/modes` answers it
 * (`oss/server/src/sessions/modes.rs` `ModesView`). Tests only: nothing in the app imports this file.
 */
import { screen } from '@testing-library/react'
import type { UserEvent } from '@testing-library/user-event'
import { copy } from './copy'
import { SESSION_MODES, type SessionMode, type SessionModes } from './types'

/** A session that never picked a mode, on an agent with no cap and no HITL: the legacy level is `auto`. */
export const freshModes: SessionModes = {
  desired: null,
  effective: 'auto',
  managed: false,
  ceiling: 'auto',
  canonical: SESSION_MODES.map((mode) => ({ mode, enabled: true })),
  agent_modes: [],
  current_agent_mode_id: null,
  warnings: [],
}

export const modesView = (over: Partial<SessionModes> = {}): SessionModes => ({
  ...freshModes,
  ...over,
})

/** The canonical rows of an agent capped at `ceiling`: every mode above it is disabled with the server's reason. */
export const cappedAt = (ceiling: SessionMode): SessionModes['canonical'] =>
  SESSION_MODES.map((mode) =>
    SESSION_MODES.indexOf(mode) <= SESSION_MODES.indexOf(ceiling)
      ? { mode, enabled: true }
      : { mode, enabled: false, reason: 'above_ceiling' },
  )

/** One of each kind of agent mode: pickable, above the ceiling, and a harness whose own modes are display-only. */
export const agentModes: SessionModes['agent_modes'] = [
  {
    id: 'plan',
    name: 'Plan Mode',
    description: 'Plans without making changes',
    selectable: true,
    counts_as: 'plan',
  },
  {
    id: 'bypassPermissions',
    name: 'Bypass Permissions',
    description: null,
    selectable: false,
    counts_as: 'auto',
    reason: 'above_ceiling',
  },
  {
    id: 'read-only',
    name: 'Read Only',
    description: null,
    selectable: false,
    counts_as: 'auto',
    reason: 'agent_mode_not_selectable',
  },
]

/**
 * Open the "Agent modes" submenu from the keyboard. jsdom has no layout, so a submenu opened by hover starts closing as
 * the pointer leaves its trigger on the way to a row (a browser keeps it open); the keyboard has no such path.
 */
export async function openAgentModes(user: UserEvent) {
  const trigger = await screen.findByRole('menuitem', { name: copy.agentModes })
  trigger.focus()
  await user.keyboard('{ArrowRight}')
}

/** Activate a menu row from the keyboard (see `openAgentModes`: no pointer travel into a submenu). */
export async function chooseByKeyboard(user: UserEvent, row: HTMLElement) {
  row.focus()
  await user.keyboard('{Enter}')
}
